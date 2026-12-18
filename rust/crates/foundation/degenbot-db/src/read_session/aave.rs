//! The coherent Aave market and account aggregates (ADR-112 D4).
//!
//! A market's read population — the users holding debt, the price oracle it is
//! valued against, and the asset set those prices cover — is one fact about one
//! market state. Read as independent handles it is three facts from three
//! instants, and an analysis can value a user population against an oracle or
//! an asset set that it never held. [`AaveMarketSnapshot`] binds them.
//!
//! [`AaveAccountSnapshot`] binds one account's whole read: its user row, its
//! collateral positions, its debt positions, and its collateral configuration.
//! Those four are the complete input of one health-factor evaluation, and a
//! position set read beside a configuration map from another instant reports a
//! health factor no chain state ever had.
//!
//! Both run the same `DegenbotDb::fetch_aave_*_on_conn` bodies the raw doors
//! run, inside this session's one transaction, so the aggregate and the raw
//! output cannot drift.
//!
//! The account door is constrained to the session's own market: the user row is
//! looked up by `(market_id, user_id)`, so a user id from another market on the
//! same database misses instead of reading that market's positions under this
//! market's scope.
//!
//! A position identity names its market by the pool CONTRACT rather than by a
//! market id, so the market-scoped aggregates above cannot answer it: the market
//! id is what the read resolves. [`AavePositionReader`] is that read — one
//! transaction whose first statement resolves the market, and [`AavePositionRead`]
//! as the only value it hands out — so a caller that refuses a stale market pays
//! for no account rows, and a caller that reads an account cannot pair it with a
//! market row from another instant.
//!
//! A file-backed position cut joins shared maintenance participation for its
//! whole closure, so an exclusive maintenance operation refuses the read
//! instead of reshaping the file mid-cut; an in-memory handle has no file
//! identity to fence, and its exploratory read is unchanged.

use std::collections::HashMap;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::Arc;

use rusqlite::{Connection, Transaction};

use crate::aave::{AaveCollateralPositionRecord, AaveDebtPositionRecord, AaveUserRecord};
use crate::connection::DegenbotDb;
use crate::maintenance::ParticipantGuard;
use crate::read_session::error::ScopeError;
use crate::read_session::{
    Observation, Observe, Policy, ReadError, ReadSession, RequireCurrent, ScopeStatus,
};
use crate::rows::AaveV3MarketRow;
use crate::sync::identity::{ProjectionFamily, ProjectionId};
use crate::sync::registry::RunRegistry;

/// One Aave market's read population: the users holding debt, the market's
/// price oracle, and the asset addresses that oracle prices, all read in one
/// transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveMarketSnapshot {
    market_id: i64,
    users_with_debt: Vec<AaveUserRecord>,
    oracle_address: Option<String>,
    asset_addresses: Vec<String>,
}

impl AaveMarketSnapshot {
    /// The market this snapshot was read under.
    #[must_use]
    pub const fn market_id(&self) -> i64 {
        self.market_id
    }

    /// The users holding at least one debt position, in row order.
    #[must_use]
    pub fn users_with_debt(&self) -> &[AaveUserRecord] {
        &self.users_with_debt
    }

    /// The market's `PRICE_ORACLE` contract address, when it registers one.
    #[must_use]
    pub fn oracle_address(&self) -> Option<&str> {
        self.oracle_address.as_deref()
    }

    /// The distinct underlying-token addresses of the market's assets, sorted.
    #[must_use]
    pub fn asset_addresses(&self) -> &[String] {
        &self.asset_addresses
    }
}

/// One Aave account's whole read: its user row, its collateral positions, its
/// debt positions, and its collateral configuration, all read in one
/// transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveAccountSnapshot {
    user: AaveUserRecord,
    collateral_positions: Vec<AaveCollateralPositionRecord>,
    debt_positions: Vec<AaveDebtPositionRecord>,
    collateral_config: HashMap<i64, bool>,
}

impl AaveAccountSnapshot {
    /// The account's user row, carrying the market it belongs to.
    #[must_use]
    pub const fn user(&self) -> &AaveUserRecord {
        &self.user
    }

    /// The account's collateral positions.
    #[must_use]
    pub fn collateral_positions(&self) -> &[AaveCollateralPositionRecord] {
        &self.collateral_positions
    }

    /// The account's debt positions.
    #[must_use]
    pub fn debt_positions(&self) -> &[AaveDebtPositionRecord] {
        &self.debt_positions
    }

    /// The account's `asset_id` → `enabled` collateral configuration.
    #[must_use]
    pub const fn collateral_config(&self) -> &HashMap<i64, bool> {
        &self.collateral_config
    }
}

impl<P: Policy> ReadSession<'_, P> {
    /// The coherent read population of this session's market: the users holding
    /// debt (`limit` sliced after the debt filter), the price oracle, and the
    /// sorted asset addresses, all from one transaction.
    ///
    /// Every policy can read the market rows its own admission already judged:
    /// the policy gates admission, not the relational reads behind it.
    ///
    /// A market with no rows reads as an empty population, no oracle, and no
    /// assets — that is what the raw reads answer for an unseeded market, not a
    /// refusal.
    ///
    /// # Errors
    ///
    /// [`ReadError::Scope`] when this session's scope is not an Aave market, and
    /// [`ReadError::Db`] when a query fails or a stored column does not decode.
    pub fn aave_market_snapshot(
        &self,
        limit: Option<i64>,
    ) -> Result<AaveMarketSnapshot, ReadError> {
        market_snapshot_on(&self.transaction, market_id(self.scope())?, limit)
    }

    /// The coherent read of `user_id` within this session's market, or `None`
    /// when that market holds no such account.
    ///
    /// # Errors
    ///
    /// [`ReadError::Scope`] when this session's scope is not an Aave market, and
    /// [`ReadError::Db`] when a query fails or a stored column does not decode.
    pub fn aave_account(&self, user_id: i64) -> Result<Option<AaveAccountSnapshot>, ReadError> {
        account_on(&self.transaction, market_id(self.scope())?, user_id)
    }
}

/// The market id a session scope reads, or the family refusal.
///
/// # Errors
///
/// [`ReadError::Scope`] when the scope's family is not an Aave market.
fn market_id(scope: &ProjectionId) -> Result<i64, ReadError> {
    match scope.family() {
        ProjectionFamily::AaveMarket(market_id) => Ok(market_id),
        family @ ProjectionFamily::PoolExchange { .. } => {
            Err(ScopeError::NotAnAaveMarket { family }.into())
        }
    }
}

/// The one market-snapshot body: the three raw reads the aggregate binds, run
/// on the caller's connection.
///
/// # Errors
///
/// [`ReadError::Db`] when a query fails or a stored column does not decode.
fn market_snapshot_on(
    connection: &Connection,
    market_id: i64,
    limit: Option<i64>,
) -> Result<AaveMarketSnapshot, ReadError> {
    Ok(AaveMarketSnapshot {
        market_id,
        users_with_debt: DegenbotDb::fetch_aave_users_with_debt_on_conn(
            connection, market_id, limit,
        )?,
        oracle_address: DegenbotDb::fetch_aave_oracle_address_on_conn(connection, market_id)?,
        asset_addresses: DegenbotDb::fetch_aave_asset_addresses_on_conn(connection, market_id)?,
    })
}

/// The one account-snapshot body: the user row resolves first, and everything
/// else is read for that resolved account.
///
/// # Errors
///
/// [`ReadError::Db`] when a query fails or a stored column does not decode.
fn account_on(
    connection: &Connection,
    market_id: i64,
    user_id: i64,
) -> Result<Option<AaveAccountSnapshot>, ReadError> {
    match DegenbotDb::fetch_aave_user_record_by_id_on_conn(connection, market_id, user_id)? {
        Some(user) => Ok(Some(account_for(connection, user)?)),
        None => Ok(None),
    }
}

/// The address-keyed account body [`AavePositionRead::account`] runs: the
/// account's user row resolves against the session's own market, so an address
/// that belongs to another market on the same database misses rather than
/// reading that market's positions here.
///
/// # Errors
///
/// [`ReadError::Db`] when a query fails or a stored column does not decode.
fn account_by_address_on(
    connection: &Connection,
    market_id: i64,
    address: &str,
) -> Result<Option<AaveAccountSnapshot>, ReadError> {
    match DegenbotDb::fetch_aave_user_record_by_address_on_conn(connection, market_id, address)? {
        Some(user) => Ok(Some(account_for(connection, user)?)),
        None => Ok(None),
    }
}

/// Everything one resolved user row carries: its collateral positions, its debt
/// positions, and its collateral configuration.
///
/// # Errors
///
/// [`ReadError::Db`] when a query fails or a stored column does not decode.
fn account_for(
    connection: &Connection,
    user: AaveUserRecord,
) -> Result<AaveAccountSnapshot, ReadError> {
    Ok(AaveAccountSnapshot {
        collateral_positions: DegenbotDb::fetch_aave_collateral_positions_on_conn(
            connection, user.id,
        )?,
        debt_positions: DegenbotDb::fetch_aave_debt_positions_on_conn(connection, user.id)?,
        collateral_config: DegenbotDb::fetch_aave_collateral_config_map_on_conn(
            connection, user.id,
        )?,
        user,
    })
}

/// The typed read-session factory a position observer holds: the database
/// handle, privately, and the one address-keyed door that reads it.
///
/// A position identity names its market by the pool CONTRACT rather than by a
/// market id, so the read cannot open a market-scoped session up front — the
/// market id is what the first read resolves. [`AavePositionRead`] is that
/// read: one transaction, the market resolution inside it, and the account's
/// rows available only through the session the door mints.
#[derive(Clone)]
pub struct AavePositionReader {
    db: Arc<DegenbotDb>,
}

impl AavePositionReader {
    /// The reader over `db`'s Aave state.
    #[must_use]
    pub const fn new(db: Arc<DegenbotDb>) -> Self {
        Self { db }
    }

    /// Run `read` inside ONE deferred read transaction over the market
    /// `pool_address` resolves to on `chain_id`.
    ///
    /// The market lookup establishes the transaction's snapshot, so every read
    /// the closure takes re-enters one cut: a caller cannot pair a market row
    /// from one instant with an account row from another, and a caller that
    /// stops after the market row pays for no account read at all. No provider
    /// is reachable from the session, so no RPC can run inside `SQLite`.
    ///
    /// A file-backed read joins shared maintenance participation for its whole
    /// closure — an exclusive maintenance operation refuses the read instead of
    /// reshaping the file mid-cut. An in-memory handle has no file identity to
    /// fence or join, so its exploratory read is unchanged.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when the participation hold or the read transaction
    /// cannot be taken or the market lookup fails — including a held exclusive
    /// maintenance fence — and whatever the closure itself returns.
    pub fn read<R>(
        &self,
        chain_id: i64,
        pool_address: &str,
        read: impl FnOnce(&AavePositionRead<'_>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError> {
        self.position_cut::<Observe, R>(chain_id, pool_address, (), read)
    }

    /// The [`RequireCurrent`] twin of [`Self::read`]: the same one-transaction
    /// market resolution, admitted as a current read of the market's Aave state
    /// before any row is read (ADR-112 D7 activation).
    ///
    /// The caller acquires `observation` before this call — no provider is
    /// reachable from the transaction. When the pool address resolves an
    /// active market, the market's run record and projection fence must admit a
    /// current read (lifecycle `Following`, derived health `Live`, fresh
    /// evidence): a refusal runs no closure and downgrades to nothing. A pool
    /// address no active market serves still runs the closure with no market —
    /// that is a fact about the request, and the caller answers it in its own
    /// vocabulary. The admitted [`ScopeStatus`] is carried on the session and
    /// exposed as [`AavePositionRead::current_status`].
    ///
    /// # Errors
    ///
    /// [`ReadError::UntrackedHandle`] on an in-memory handle,
    /// [`ReadError::Refused`] when the market's status does not admit a current
    /// read, [`ReadError::ObservationStale`] when the evidence is older than
    /// [`crate::read_session::OBSERVATION_MAX_AGE_MS`], and every
    /// [`Self::read`] failure.
    pub fn read_current<R>(
        &self,
        chain_id: i64,
        pool_address: &str,
        observation: Observation,
        read: impl FnOnce(&AavePositionRead<'_, RequireCurrent>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError> {
        self.read_current_at(
            chain_id,
            pool_address,
            observation,
            crate::read_session::now_ms(),
            read,
        )
    }

    /// [`Self::read_current`] against an explicit clock, so a test can place
    /// the evidence and the heartbeat judgment at the same instant.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::read_current`].
    pub(crate) fn read_current_at<R>(
        &self,
        chain_id: i64,
        pool_address: &str,
        observation: Observation,
        now_ms: i64,
        read: impl FnOnce(&AavePositionRead<'_, RequireCurrent>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError> {
        self.position_cut::<RequireCurrent, R>(chain_id, pool_address, (observation, now_ms), read)
    }

    /// The one private position cut both doors open: shared maintenance
    /// participation, one deferred transaction, the market resolution inside
    /// it, and the optional policy admission — the two doors differ only in
    /// what they admit and what they hand the closure.
    ///
    /// The market lookup establishes the transaction's snapshot, so the
    /// admission and every read the closure takes re-enter one cut, and a
    /// caller that stops after the market row pays for no account read at all.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when the participation hold or the read transaction
    /// cannot be taken or the market lookup fails, and the policy's own typed
    /// refusal when the resolved market does not admit the read.
    fn position_cut<P, R>(
        &self,
        chain_id: i64,
        pool_address: &str,
        admission: P::Input,
        read: impl FnOnce(&AavePositionRead<'_, P>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError>
    where
        P: PositionAdmission,
    {
        let database = self.db.main_database_file();
        let _participant = database
            .as_deref()
            .map(ParticipantGuard::acquire)
            .transpose()?;
        let mut guard = self.db.lock();
        let transaction = guard.transaction()?;
        let market = DegenbotDb::fetch_aave_market_by_pool_address_on_conn(
            &transaction,
            chain_id,
            pool_address,
        )?;
        let admitted = P::admit_position(
            database.as_deref(),
            &transaction,
            market.as_ref(),
            admission,
        )?;
        let session = AavePositionRead {
            transaction,
            market,
            admitted,
            _policy: PhantomData,
        };
        let outcome = read(&session);
        drop(session);
        outcome
    }
}

/// What one position cut's policy admits before the closure runs: the optional
/// admission beside the cut's deferred transaction and market resolution.
///
/// [`Observe`] admits nothing — the exploratory cut runs against whatever its
/// snapshot holds. [`RequireCurrent`] admits the market's [`ScopeStatus`], the
/// same judgment [`DegenbotDb::require_current`] performs for that scope.
trait PositionAdmission: Policy {
    /// The judgment input the door supplies: nothing for the exploratory cut,
    /// the caller's acquired evidence and the read's clock for the current one.
    type Input;

    /// The value the cut carries as its admission, or `None` when the pool
    /// address resolved no market and no scope exists to admit.
    ///
    /// # Errors
    ///
    /// [`ReadError::UntrackedHandle`] when the policy admits a scope and the
    /// handle is in-memory, and the policy's own typed refusal when the
    /// resolved market's status does not admit the read.
    fn admit_position(
        database: Option<&Path>,
        connection: &Connection,
        market: Option<&AaveV3MarketRow>,
        input: Self::Input,
    ) -> Result<Option<Self::Admitted>, ReadError>;
}

impl PositionAdmission for Observe {
    type Input = ();

    fn admit_position(
        _database: Option<&Path>,
        _connection: &Connection,
        _market: Option<&AaveV3MarketRow>,
        _input: Self::Input,
    ) -> Result<Option<Self::Admitted>, ReadError> {
        Ok(Some(()))
    }
}

impl PositionAdmission for RequireCurrent {
    type Input = (Observation, i64);

    fn admit_position(
        database: Option<&Path>,
        connection: &Connection,
        market: Option<&AaveV3MarketRow>,
        (evidence, now_ms): Self::Input,
    ) -> Result<Option<Self::Admitted>, ReadError> {
        let Some(database) = database else {
            return Err(ReadError::UntrackedHandle);
        };
        let Some(market) = market else {
            return Ok(None);
        };
        let scope = ProjectionId::aave_market(database, market.id)?;
        let registry = RunRegistry::new(database)?;
        <ScopeStatus as super::Admission<RequireCurrent>>::admit(
            &registry, connection, &scope, evidence, now_ms,
        )
        .map(Some)
    }
}

/// One address-keyed Aave position read: the market its pool contract resolves
/// to, the [`ScopeStatus`] its policy admitted it under (exposed only for
/// [`RequireCurrent`]), and — through this session — one account's whole read,
/// from one transaction.
///
/// The market is optional because a pool address no active market serves is a
/// fact about the request: the door answers it rather than refusing, so the
/// caller states that refusal in its own vocabulary. An account door taken on a
/// session that resolved no market answers `Ok(None)` — a market that is not
/// there holds no account — and a caller that already answered its market
/// refusal never asks.
///
/// # What the session deliberately has no door to
///
/// ```compile_fail
/// use degenbot_db::read_session::AavePositionRead;
///
/// fn connection(read: &AavePositionRead<'_>) -> &rusqlite::Connection {
///     read.connection()
/// }
/// ```
///
/// ```compile_fail
/// use degenbot_db::read_session::AavePositionRead;
///
/// fn commit(read: &AavePositionRead<'_>) {
///     read.commit();
/// }
/// ```
///
/// ```compile_fail
/// use degenbot_db::read_session::AavePositionRead;
///
/// fn mint(read: &AavePositionRead<'_>) -> AavePositionRead<'_> {
///     AavePositionRead {
///         transaction: read.transaction,
///         market: None,
///         admitted: None,
///         _policy: std::marker::PhantomData,
///     }
/// }
/// ```
///
/// The refusals above name absent methods and private fields rather than absent
/// types: [`AavePositionReader::read`] is the only way in. The admitted status
/// is exposed only on the [`RequireCurrent`] cut, so an exploratory session
/// cannot pose as an admitted one:
///
/// ```compile_fail
/// use degenbot_db::read_session::{AavePositionRead, Observe};
///
/// fn admitted_status(read: &AavePositionRead<'_, Observe>) {
///     let _ = read.current_status();
/// }
/// ```
pub struct AavePositionRead<'tx, P: Policy = Observe> {
    transaction: Transaction<'tx>,
    market: Option<AaveV3MarketRow>,
    admitted: Option<P::Admitted>,
    _policy: PhantomData<P>,
}

impl<P: Policy> AavePositionRead<'_, P> {
    /// The active market this session's pool address resolves to, or `None`
    /// when no active market on the chain serves that pool.
    #[must_use]
    pub fn market(&self) -> Option<&AaveV3MarketRow> {
        self.market.as_ref()
    }

    /// The `PRICE_ORACLE` contract address this market registers, read INSIDE
    /// this session's one transaction.
    ///
    /// A valuation takes its oracle from here rather than from a read of its
    /// own: a concurrent `PriceOracleUpdated` that commits after this cut is
    /// invisible to it, so a new oracle can never be paired with a position
    /// read before it.
    ///
    /// `Ok(None)` when the market registers no `PRICE_ORACLE` row.
    /// [`ReadError::NoMarket`] when this session resolved no market at all:
    /// "this pool has no market" is not the same fact as "the market names no
    /// oracle", and an unreadable oracle row is [`ReadError::Db`].
    ///
    /// # Errors
    ///
    /// [`ReadError::NoMarket`] when this session resolved no market, and
    /// [`ReadError::Db`] when the query fails or the stored column does not
    /// decode.
    pub fn oracle_address(&self) -> Result<Option<String>, ReadError> {
        let Some(market) = self.market.as_ref() else {
            return Err(ReadError::NoMarket);
        };
        Ok(DegenbotDb::fetch_aave_oracle_address_on_conn(
            &self.transaction,
            market.id,
        )?)
    }

    /// The whole read of the account at `account_address` within this
    /// session's market — its user row, its collateral positions, its debt
    /// positions, and its collateral configuration — from this session's one
    /// transaction.
    ///
    /// `Ok(None)` when this session resolved no market (such a market holds no
    /// account) or when the market holds no row for that address.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails or a stored column does not decode.
    pub fn account(&self, account_address: &str) -> Result<Option<AaveAccountSnapshot>, ReadError> {
        let Some(market) = self.market.as_ref() else {
            return Ok(None);
        };
        account_by_address_on(&self.transaction, market.id, account_address)
    }
}

impl AavePositionRead<'_, RequireCurrent> {
    /// The [`ScopeStatus`] this read was admitted under, read once inside its
    /// own transaction — the same judgment
    /// [`DegenbotDb::require_current`](crate::connection::DegenbotDb::require_current)
    /// admits for the same scope.
    ///
    /// `None` when the pool address resolved no market: no scope exists whose
    /// status could admit, and the no-market answer is the closure's to give.
    #[must_use]
    pub fn current_status(&self) -> Option<&ScopeStatus> {
        self.admitted.as_ref()
    }
}
