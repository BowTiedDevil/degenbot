//! The typed preparation transaction (ADR-112 D2/D5, M1.8d).
//!
//! A chunk's read phase needs two things no commit-time door can give it: the
//! relational starting point its resolution consumes, and the verification rows
//! its pre-commit comparisons judge. Both are reads, but the seed is not only a
//! read — it interns the identities resolution may name — and ADR-112 D2 scopes
//! every updater seed to the writer's own transaction. The plan forbids RPC
//! inside a database transaction, so the window that carries this work cannot be
//! the chunk's commit: it is a SHORT, SYNCHRONOUS transaction beside it.
//!
//! [`AavePreparationTx`] is that window. `CatchUpWriter::prepare` and
//! `ContinuousWriter::prepare` mint it through one [`run_preparation`] window: the
//! shared window proves the held fence and the registry mirror, the caller proves
//! its own capability's cursor claim — the catch-up's resumable cursor, or the
//! continuous run's exact branch position with the numeric mirror beside it — runs
//! the caller's synchronous body over the transaction, reconciles the fence a
//! second time, and commits before it returns, so no transaction, connection
//! guard, or statement is ever held across an `.await`. The value hands out
//! neither: no connection or transaction accessor, no SQL text, no cursor write,
//! no registry write. Its typed doors are the chunk seed's reads and interning
//! writes — the same `_on_conn` bodies the write substrate owns, called on the
//! preparation's own transaction — and, on the Aave side, the verification read
//! set the pre-commit comparison already reads through the committed chunk.
//!
//! A preparation never advances the run: it writes no cursor, no registry
//! mirror, and no lifecycle. What it interns is inert until a delta references
//! it, so a preparation that commits leaves only identities behind and a
//! preparation that refuses leaves nothing at all — its own transaction rolls
//! back, including the identities it had already written (ADR-105 D4's interning
//! rule, now stated as one transaction instead of one implicit transaction per
//! statement).
//!
//! ```compile_fail
//! # use degenbot_db::sync::AavePreparationTx;
//! // The capability mints the preparation transaction; no caller can construct
//! // or forge one.
//! fn mint() -> AavePreparationTx<'static> { AavePreparationTx::new() }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::AavePreparationTx;
//! // The preparation is a typed surface, not a borrowed connection.
//! fn escape(prepare: &AavePreparationTx<'_>) -> &rusqlite::Connection { prepare }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::AavePreparationTx;
//! // Neither SQL text nor transaction control crosses the boundary.
//! fn roll(prepare: AavePreparationTx<'_>) { prepare.rollback(); }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::AavePreparationTx;
//! // The preparation cannot move the cursor or the run it belongs to: those
//! // writes are the chunk commit's, and only after its own preflight.
//! fn advance(prepare: &AavePreparationTx<'_>) { prepare.write_market_cursor(); }
//! ```
//!
//! The surface that does exist compiles, so the refusals above name absent
//! methods rather than absent types:
//!
//! ```no_run
//! use degenbot_db::sync::continuous::{AavePreparationTx, ChunkPreparationError, CatchUpWriter};
//!
//! fn pending(_writer: &CatchUpWriter<'_>, _prepare: &AavePreparationTx<'_>) {}
//!
//! fn body(error: ChunkPreparationError<degenbot_db::DbError>) -> Option<degenbot_db::DbError> {
//!     match error {
//!         ChunkPreparationError::Sync(_) => None,
//!         ChunkPreparationError::Prepare(error) => Some(error),
//!     }
//! }
//! ```
//!
//! # Fixture support
//!
//! The seed loaders are also driven by this crate's and `degenbot-aave`'s
//! in-crate fixtures, which own a raw connection and no writer. That support is
//! the `sql-ledger`-gated [`AavePreparation`] implementation for
//! `rusqlite::Connection`: it states the same doors over a caller's connection, so
//! a fixture proves the production read and interning bodies instead of a
//! parallel copy. No production build carries it.

use rusqlite::Connection;

use crate::aave_updater::AaveUpdaterDb;
use crate::error::DbError;
use crate::sync::error::{CursorClaim, SyncError};
use crate::sync::fence::ProjectionWriterGuard;
use crate::sync::registry::{RunRegistry, StartedRun};
use crate::sync::tx;

/// One short Aave preparation window: the transaction a chunk's seed reads and
/// interns on, and the transaction its verification rows are loaded from, before
/// the driver returns to its asynchronous acquisition.
///
/// The type is minted only by
/// [`CatchUpWriter::prepare`](crate::sync::continuous::CatchUpWriter::prepare) and
/// [`ContinuousWriter::prepare`](crate::sync::continuous::ContinuousWriter::prepare),
/// over the transaction the minting capability has already checked against the
/// held fence, its own cursor claim, and the registry mirror, and that it commits
/// as soon as the caller's synchronous body returns.
#[derive(Debug)]
pub struct AavePreparationTx<'tx> {
    transaction: &'tx Connection,
}

/// Why one preparation phase failed: the capability's own coordination verdict,
/// or the caller's seed/verification body.
///
/// The split is load-bearing in the same way [`ChunkCommitError`]'s is: a
/// fence, cursor, or registry refusal is the capability's verdict about the run,
/// so it reaches the driver as a [`SyncError`]; anything the caller's body
/// returns is that body's own typed refusal — a seed decode, a malformed stored
/// column, an interning write — and reaches the driver unchanged.
///
/// [`ChunkCommitError`]: crate::sync::continuous::catch_up::ChunkCommitError
#[derive(Debug)]
pub enum ChunkPreparationError<E> {
    /// The capability refused the preparation: a replaced or missing fence, a
    /// moved authoritative cursor or registry mirror, a superseded run, or a
    /// failed transaction.
    Sync(SyncError),
    /// The caller's preparation body refused.
    Prepare(E),
}

impl<E> ChunkPreparationError<E> {
    /// The capability's refusal, or the body's own failure, as the
    /// [`SyncError`] form when the body's failures have one.
    ///
    /// # Errors
    ///
    /// [`SyncError::Db`] when the body's failure is a database refusal.
    pub fn into_sync(self) -> SyncError
    where
        E: Into<DbError>,
    {
        match self {
            Self::Sync(error) => error,
            Self::Prepare(error) => SyncError::from(error.into()),
        }
    }
}

impl<E> From<SyncError> for ChunkPreparationError<E> {
    fn from(error: SyncError) -> Self {
        Self::Sync(error)
    }
}

impl<E: std::fmt::Display> std::fmt::Display for ChunkPreparationError<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sync(error) => error.fmt(formatter),
            Self::Prepare(error) => error.fmt(formatter),
        }
    }
}

impl<E: std::fmt::Debug + std::fmt::Display> std::error::Error for ChunkPreparationError<E> {}

/// One preparation phase: reconcile the held fence, prove the caller's own
/// cursor claim, preflight the registry mirror, run `prepare` over the minted
/// [`AavePreparationTx`], reconcile the fence again, and commit.
///
/// The phase is synchronous end to end, so no transaction, connection guard,
/// or statement of it can cross an `.await`: a synchronous `fn` cannot await,
/// and the body it runs is a synchronous `FnOnce`. What differs between the two
/// chunk kinds is which claim the authoritative row must hold, so each caller
/// hands its own `check` and the window runs it inside the transaction the
/// fence, the mirror, and the body all share.
///
/// # Errors
///
/// [`ChunkPreparationError::Sync`] for a replaced or missing fence, an
/// authoritative cursor or registry mirror that moved, a superseded run, or a
/// failed transaction (every one of them examined before or after the body,
/// so nothing the body wrote survives a refusal), and
/// [`ChunkPreparationError::Prepare`] for the body's own refusal, whose
/// transaction is dropped and rolled back.
pub(crate) fn run_preparation<T, E>(
    db: &AaveUpdaterDb<'_>,
    guard: &ProjectionWriterGuard,
    run: &StartedRun,
    mirror: &CursorClaim,
    check: impl FnOnce(&Connection) -> Result<(), SyncError>,
    prepare: impl FnOnce(&AavePreparationTx<'_>) -> Result<T, E>,
) -> Result<T, ChunkPreparationError<E>> {
    let mut conn = db.lock();
    let transaction = tx::write(&mut conn)
        .map_err(|error| ChunkPreparationError::Sync(SyncError::from(error)))?;
    guard.reconcile().map_err(ChunkPreparationError::Sync)?;
    check(&transaction).map_err(ChunkPreparationError::Sync)?;
    RunRegistry::preflight_on(&transaction, run, mirror).map_err(ChunkPreparationError::Sync)?;
    let prepared = prepare(&AavePreparationTx {
        transaction: &transaction,
    })
    .map_err(ChunkPreparationError::Prepare)?;
    guard.reconcile().map_err(ChunkPreparationError::Sync)?;
    transaction
        .commit()
        .map_err(|error| ChunkPreparationError::Sync(SyncError::from(error)))?;
    drop(conn);
    Ok(prepared)
}

use crate::aave::AaveGhoAsset;
use crate::connection::DegenbotDb;
#[cfg(any(test, feature = "writer"))]
use crate::schema::ScaledTokenPosition;
#[cfg(any(test, feature = "writer"))]
pub use crate::write::AssetRow;

/// The seed half of the preparation surface: the relational families a chunk's
/// resolution consumes, and the identity interning that makes those families
/// complete without a lazy query.
#[cfg(any(test, feature = "writer"))]
pub trait AavePreparation {
    /// The market's asset rows, indexed by row id and by all three token
    /// addresses.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    fn asset_rows(&self, market_id: i64) -> Result<Vec<AssetRow>, DbError>;

    /// The market's contract roles (`aave_v3_contracts`).
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    fn contract_roles(&self, market_id: i64) -> Result<Vec<AaveContractRoleRow>, DbError>;

    /// The chain's GHO row.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure, or [`DbError::MissingRow`] for a
    /// GHO row whose underlying token no longer resolves.
    fn gho_asset(&self, chain_id: i64) -> Result<Option<AaveGhoAsset>, DbError>;

    /// The market's user rows for `addresses`: chunk-start state only.
    ///
    /// An empty address set states no read at all, so an empty chunk's
    /// preparation issues no statement.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    fn user_rows(
        &self,
        market_id: i64,
        addresses: &[String],
    ) -> Result<Vec<AaveSeedUserRow>, DbError>;

    /// The market's position rows of `position`'s family for `addresses`.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    fn position_rows(
        &self,
        market_id: i64,
        position: ScaledTokenPosition,
        addresses: &[String],
    ) -> Result<Vec<AaveSeedPositionRow>, DbError>;

    /// The market's user collateral config rows for `addresses`.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    fn collateral_config_rows(
        &self,
        market_id: i64,
        addresses: &[String],
    ) -> Result<Vec<AaveCollateralConfigRow>, DbError>;

    /// Intern one ERC-20 identity: get-or-create by `(chain, address)`, with any
    /// caller-supplied metadata backfilling a NULL cell.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query or write failure.
    fn intern_erc20_token(
        &self,
        chain_id: i64,
        address: &str,
        name: Option<&str>,
        symbol: Option<&str>,
        decimals: Option<i64>,
    ) -> Result<i64, DbError>;

    /// Intern one reserve's asset row onto its three token rows.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query or write failure.
    fn intern_reserve(&self, reserve: ReserveIdentity) -> Result<i64, DbError>;

    /// Insert one user identity row by `(market_id, address)` with the row
    /// defaults. Insert-only: the door does not look up an existing row, so a
    /// caller must intern each `(market_id, address)` at most once.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query or write failure.
    fn intern_user(&self, market_id: i64, address: &str) -> Result<i64, DbError>;

    /// Intern one position identity for `(user_id, asset_id)`.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query or write failure.
    fn intern_position(
        &self,
        position: ScaledTokenPosition,
        user_id: i64,
        asset_id: i64,
    ) -> Result<i64, DbError>;
}

/// The identity facts one reserve's interning writes: the market, the three
/// token rows, the two scaled-token revisions, and the optional GHO vToken link.
///
/// The reserve's price source is deliberately absent: it is read at the reserve's
/// own dispatch position, where a same-chunk `PriceOracleUpdated` is visible, and
/// reaches the row through the chunk's own `ReserveInitialized` delta.
#[cfg(any(test, feature = "writer"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReserveIdentity {
    /// `aave_v3_markets.id`.
    pub market_id: i64,
    /// The underlying token's `erc20_tokens.id`.
    pub underlying_id: i64,
    /// The aToken's `erc20_tokens.id`.
    pub a_token_id: i64,
    /// The aToken revision the reserve starts at.
    pub a_token_revision: i64,
    /// The vToken's `erc20_tokens.id`.
    pub v_token_id: i64,
    /// The vToken revision the reserve starts at.
    pub v_token_revision: i64,
    /// The GHO token row this reserve links, when the reserve IS the GHO asset.
    pub gho_link_token_id: Option<i64>,
}

/// One `aave_v3_contracts` row as the seed reads it: the role name, its stored
/// revision (absent for a revision-less role), and its current endpoint address.
#[cfg(any(test, feature = "writer"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveContractRoleRow {
    /// The role name (`POOL`, `POOL_CONFIGURATOR`, `PRICE_ORACLE`, ...).
    pub name: String,
    /// The stored revision, absent when the row records none.
    pub revision: Option<i64>,
    /// The role's current endpoint address, as stored.
    pub address: String,
}

/// One `aave_v3_users` row as the seed reads it, with the two discount columns
/// the resolution projects.
#[cfg(any(test, feature = "writer"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveSeedUserRow {
    /// `aave_v3_users.id`.
    pub id: i64,
    /// The stored address, as stored.
    pub address: String,
    /// The stored `gho_discount` column.
    pub gho_discount: i64,
    /// The stored `stk_aave_balance` column, as its text.
    pub stk_aave_balance: Option<String>,
}

/// One `aave_v3_{collateral,debt}_positions` row as the seed reads it: the
/// natural key plus the stored balance columns.
#[cfg(any(test, feature = "writer"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveSeedPositionRow {
    /// The position row id.
    pub id: i64,
    /// The owning `aave_v3_users.id`.
    pub user_id: i64,
    /// The reserve's `aave_v3_assets.id`.
    pub asset_id: i64,
    /// The stored `balance` column.
    pub balance: String,
    /// The stored `last_index` column, absent for a fresh position.
    pub last_index: Option<String>,
}

/// One `aave_v3_user_collateral_configs` row as the seed reads it.
#[cfg(any(test, feature = "writer"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveCollateralConfigRow {
    /// The owning `aave_v3_users.id`.
    pub user_id: i64,
    /// The reserve's `aave_v3_assets.id`.
    pub asset_id: i64,
    /// The config row id.
    pub id: i64,
}

/// The per-statement bind-parameter ceiling of the bundled `SQLite`
/// (`SQLITE_MAX_VARIABLE_NUMBER`): one slot is the market id.
#[cfg(any(test, feature = "writer"))]
const SQLITE_MAX_VARIABLES: usize = 32_766;

#[cfg(any(test, feature = "writer"))]
const MARKET_ASSET_ROWS: &str = "SELECT a.id, a.a_token_revision, a.v_token_revision, \
     t_underlying.address AS underlying, t_a.address AS a_token, t_v.address AS v_token \
     FROM aave_v3_assets a \
     JOIN erc20_tokens t_underlying ON t_underlying.id = a.underlying_asset_id \
     JOIN erc20_tokens t_a ON t_a.id = a.a_token_id \
     JOIN erc20_tokens t_v ON t_v.id = a.v_token_id \
     WHERE a.market_id = ?1";

#[cfg(any(test, feature = "writer"))]
const MARKET_CONTRACT_ROLES: &str =
    "SELECT name, revision, address FROM aave_v3_contracts WHERE market_id = ?1";

// The GHO row read is the read substrate's rather than the writer's, so a
// read-only build keeps this door beside the phases that mint the transaction.
impl AavePreparationTx<'_> {
    /// The chain's GHO row, read from the preparation's own view of
    /// `aave_gho_tokens`.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_aave_gho_asset_on_conn`].
    pub fn gho_asset(&self, chain_id: i64) -> Result<Option<AaveGhoAsset>, DbError> {
        DegenbotDb::fetch_aave_gho_asset_on_conn(self.transaction, chain_id)
    }
}

// The verification reads are the write substrate's own bodies, called on the
// preparation's transaction: the compare-time half of the same pair reads them
// through the chunk apply, so both halves name one statement each.
#[cfg(any(test, feature = "writer"))]
impl AavePreparationTx<'_> {
    /// The GHO vToken revision the discount mechanism's applicability turns on.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on an unreadable revision; a missing row answers
    /// `None`.
    pub fn asset_v_token_revision(
        &self,
        market_id: i64,
        v_token_id: i64,
    ) -> Result<Option<i64>, DbError> {
        DegenbotDb::lookup_asset_v_token_revision_on_conn(self.transaction, market_id, v_token_id)
    }

    /// The verification pass's position rows of one family.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    pub fn verification_position_rows(
        &self,
        market_id: i64,
        position: ScaledTokenPosition,
        user_addresses: Option<&[alloy::primitives::Address]>,
    ) -> Result<Vec<crate::write::AaveVerificationPositionRow>, DbError> {
        DegenbotDb::verification_position_rows_on_conn(
            self.transaction,
            market_id,
            position,
            user_addresses,
        )
    }

    /// The stkAAVE balance check's user rows.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    pub fn stk_aave_holder_rows(
        &self,
        market_id: i64,
        user_addresses: Option<&[alloy::primitives::Address]>,
    ) -> Result<Vec<crate::write::AaveStkAaveHolderRow>, DbError> {
        DegenbotDb::stk_aave_holder_rows_on_conn(self.transaction, market_id, user_addresses)
    }

    /// The GHO discount check's user rows.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure.
    pub fn gho_discount_holder_rows(
        &self,
        market_id: i64,
        v_token_id: i64,
        user_addresses: Option<&[alloy::primitives::Address]>,
    ) -> Result<Vec<crate::write::AaveGhoDiscountHolderRow>, DbError> {
        DegenbotDb::gho_discount_holder_rows_on_conn(
            self.transaction,
            market_id,
            v_token_id,
            user_addresses,
        )
    }
}

// The bootstrap's interning write is the chunk dispatch's own idempotent contract
// door: a cold boot resolves the ProxyCreated roles over RPC and the chunk loop
// then re-encounters the same events, so the second encounter must find the row
// rather than duplicate it.
#[cfg(any(test, feature = "writer"))]
impl AavePreparationTx<'_> {
    /// Intern one chain-resolved contract role, idempotent by
    /// `(market, name, address)`.
    ///
    /// Returns `true` when the row was inserted and `false` when a matching row
    /// already existed, whose stored revision is left as it stands: the first
    /// resolution of a role is canonical.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query or write failure.
    pub fn intern_contract_role(
        &self,
        market_id: i64,
        name: &str,
        address: &str,
        revision: Option<i64>,
    ) -> Result<bool, DbError> {
        DegenbotDb::apply_contract_inserted_if_absent_on_conn(
            self.transaction,
            market_id,
            name,
            address,
            revision,
        )
    }
}

#[cfg(any(test, feature = "writer"))]
impl AavePreparation for AavePreparationTx<'_> {
    fn asset_rows(&self, market_id: i64) -> Result<Vec<AssetRow>, DbError> {
        market_asset_rows(self.transaction, market_id)
    }

    fn contract_roles(&self, market_id: i64) -> Result<Vec<AaveContractRoleRow>, DbError> {
        market_contract_roles(self.transaction, market_id)
    }

    fn gho_asset(&self, chain_id: i64) -> Result<Option<AaveGhoAsset>, DbError> {
        DegenbotDb::fetch_aave_gho_asset_on_conn(self.transaction, chain_id)
    }

    fn user_rows(
        &self,
        market_id: i64,
        addresses: &[String],
    ) -> Result<Vec<AaveSeedUserRow>, DbError> {
        seed_user_rows(self.transaction, market_id, addresses)
    }

    fn position_rows(
        &self,
        market_id: i64,
        position: ScaledTokenPosition,
        addresses: &[String],
    ) -> Result<Vec<AaveSeedPositionRow>, DbError> {
        seed_position_rows(self.transaction, market_id, position, addresses)
    }

    fn collateral_config_rows(
        &self,
        market_id: i64,
        addresses: &[String],
    ) -> Result<Vec<AaveCollateralConfigRow>, DbError> {
        seed_collateral_config_rows(self.transaction, market_id, addresses)
    }

    fn intern_erc20_token(
        &self,
        chain_id: i64,
        address: &str,
        name: Option<&str>,
        symbol: Option<&str>,
        decimals: Option<i64>,
    ) -> Result<i64, DbError> {
        DegenbotDb::get_or_create_erc20_token_on_conn(
            self.transaction,
            chain_id,
            address,
            name,
            symbol,
            decimals,
        )
    }

    fn intern_reserve(&self, reserve: ReserveIdentity) -> Result<i64, DbError> {
        DegenbotDb::apply_reserve_initialized_on_conn(
            self.transaction,
            reserve.market_id,
            reserve.underlying_id,
            reserve.a_token_id,
            reserve.a_token_revision,
            reserve.v_token_id,
            reserve.v_token_revision,
            None,
            reserve.gho_link_token_id,
        )
    }

    fn intern_user(&self, market_id: i64, address: &str) -> Result<i64, DbError> {
        seed_user_insert(self.transaction, market_id, address)
    }

    fn intern_position(
        &self,
        position: ScaledTokenPosition,
        user_id: i64,
        asset_id: i64,
    ) -> Result<i64, DbError> {
        seed_position_insert(self.transaction, position, user_id, asset_id)
    }
}

/// The same preparation surface over an open chunk/recovery apply transaction:
/// recovery replays retained frames in the chunk's write transaction, with no
/// separate preparation window, so its substrate seeds the market's asset,
/// contract, and GHO families over the restored rows through these typed doors.
#[cfg(any(test, feature = "writer"))]
impl AavePreparation for crate::sync::AaveChunkApply<'_> {
    fn asset_rows(&self, market_id: i64) -> Result<Vec<AssetRow>, DbError> {
        market_asset_rows(self.transaction, market_id)
    }

    fn contract_roles(&self, market_id: i64) -> Result<Vec<AaveContractRoleRow>, DbError> {
        market_contract_roles(self.transaction, market_id)
    }

    fn gho_asset(&self, chain_id: i64) -> Result<Option<AaveGhoAsset>, DbError> {
        DegenbotDb::fetch_aave_gho_asset_on_conn(self.transaction, chain_id)
    }

    fn user_rows(
        &self,
        market_id: i64,
        addresses: &[String],
    ) -> Result<Vec<AaveSeedUserRow>, DbError> {
        seed_user_rows(self.transaction, market_id, addresses)
    }

    fn position_rows(
        &self,
        market_id: i64,
        position: ScaledTokenPosition,
        addresses: &[String],
    ) -> Result<Vec<AaveSeedPositionRow>, DbError> {
        seed_position_rows(self.transaction, market_id, position, addresses)
    }

    fn collateral_config_rows(
        &self,
        market_id: i64,
        addresses: &[String],
    ) -> Result<Vec<AaveCollateralConfigRow>, DbError> {
        seed_collateral_config_rows(self.transaction, market_id, addresses)
    }

    fn intern_erc20_token(
        &self,
        chain_id: i64,
        address: &str,
        name: Option<&str>,
        symbol: Option<&str>,
        decimals: Option<i64>,
    ) -> Result<i64, DbError> {
        DegenbotDb::get_or_create_erc20_token_on_conn(
            self.transaction,
            chain_id,
            address,
            name,
            symbol,
            decimals,
        )
    }

    fn intern_reserve(&self, reserve: ReserveIdentity) -> Result<i64, DbError> {
        DegenbotDb::apply_reserve_initialized_on_conn(
            self.transaction,
            reserve.market_id,
            reserve.underlying_id,
            reserve.a_token_id,
            reserve.a_token_revision,
            reserve.v_token_id,
            reserve.v_token_revision,
            None,
            reserve.gho_link_token_id,
        )
    }

    fn intern_user(&self, market_id: i64, address: &str) -> Result<i64, DbError> {
        seed_user_insert(self.transaction, market_id, address)
    }

    fn intern_position(
        &self,
        position: ScaledTokenPosition,
        user_id: i64,
        asset_id: i64,
    ) -> Result<i64, DbError> {
        seed_position_insert(self.transaction, position, user_id, asset_id)
    }
}

/// The FIXTURE-ONLY preparation surface over a caller's own connection: the same
/// doors [`AavePreparationTx`] exposes, so an in-crate fixture with no writer
/// drives the production read and interning bodies instead of a parallel copy.
///
/// Nothing here is a production door: this implementation holds no fence, no run,
/// and no transaction this capability opened, and it compiles only for this
/// crate's tests and the `sql-ledger` fixture lane.
#[cfg(any(test, feature = "sql-ledger"))]
impl AavePreparation for Connection {
    fn asset_rows(&self, market_id: i64) -> Result<Vec<AssetRow>, DbError> {
        market_asset_rows(self, market_id)
    }

    fn contract_roles(&self, market_id: i64) -> Result<Vec<AaveContractRoleRow>, DbError> {
        market_contract_roles(self, market_id)
    }

    fn gho_asset(&self, chain_id: i64) -> Result<Option<AaveGhoAsset>, DbError> {
        DegenbotDb::fetch_aave_gho_asset_on_conn(self, chain_id)
    }

    fn user_rows(
        &self,
        market_id: i64,
        addresses: &[String],
    ) -> Result<Vec<AaveSeedUserRow>, DbError> {
        seed_user_rows(self, market_id, addresses)
    }

    fn position_rows(
        &self,
        market_id: i64,
        position: ScaledTokenPosition,
        addresses: &[String],
    ) -> Result<Vec<AaveSeedPositionRow>, DbError> {
        seed_position_rows(self, market_id, position, addresses)
    }

    fn collateral_config_rows(
        &self,
        market_id: i64,
        addresses: &[String],
    ) -> Result<Vec<AaveCollateralConfigRow>, DbError> {
        seed_collateral_config_rows(self, market_id, addresses)
    }

    fn intern_erc20_token(
        &self,
        chain_id: i64,
        address: &str,
        name: Option<&str>,
        symbol: Option<&str>,
        decimals: Option<i64>,
    ) -> Result<i64, DbError> {
        DegenbotDb::get_or_create_erc20_token_on_conn(
            self, chain_id, address, name, symbol, decimals,
        )
    }

    fn intern_reserve(&self, reserve: ReserveIdentity) -> Result<i64, DbError> {
        DegenbotDb::apply_reserve_initialized_on_conn(
            self,
            reserve.market_id,
            reserve.underlying_id,
            reserve.a_token_id,
            reserve.a_token_revision,
            reserve.v_token_id,
            reserve.v_token_revision,
            None,
            reserve.gho_link_token_id,
        )
    }

    fn intern_user(&self, market_id: i64, address: &str) -> Result<i64, DbError> {
        seed_user_insert(self, market_id, address)
    }

    fn intern_position(
        &self,
        position: ScaledTokenPosition,
        user_id: i64,
        asset_id: i64,
    ) -> Result<i64, DbError> {
        seed_position_insert(self, position, user_id, asset_id)
    }
}

/// The market's asset rows: the seed's asset projection, decoded to
/// [`AssetRow`].
#[cfg(any(test, feature = "writer"))]
fn market_asset_rows(conn: &Connection, market_id: i64) -> Result<Vec<AssetRow>, DbError> {
    let mut statement = conn.prepare(MARKET_ASSET_ROWS)?;
    let mut rows = statement.query(rusqlite::params![market_id])?;
    let mut assets = Vec::new();
    while let Some(row) = rows.next()? {
        assets.push(decode_asset_row(row)?);
    }
    Ok(assets)
}

/// One row of the asset projection (the substrate lookups' exact column order).
/// A NULL revision decodes to 0 (the schema's absent encoding); a revision
/// outside `u32` also decodes to 0.
#[cfg(any(test, feature = "writer"))]
fn decode_asset_row(row: &rusqlite::Row<'_>) -> Result<AssetRow, rusqlite::Error> {
    Ok(AssetRow {
        id: row.get(0)?,
        a_token_revision: row
            .get::<_, Option<i64>>(1)?
            .map_or(0, |v| u32::try_from(v).unwrap_or(0)),
        v_token_revision: row
            .get::<_, Option<i64>>(2)?
            .map_or(0, |v| u32::try_from(v).unwrap_or(0)),
        underlying_token_address: row.get::<_, String>(3)?,
        a_token_address: row.get::<_, String>(4)?,
        v_token_address: row.get::<_, String>(5)?,
    })
}

/// The market's contract roles.
#[cfg(any(test, feature = "writer"))]
fn market_contract_roles(
    conn: &Connection,
    market_id: i64,
) -> Result<Vec<AaveContractRoleRow>, DbError> {
    let mut statement = conn.prepare(MARKET_CONTRACT_ROLES)?;
    let mut rows = statement.query(rusqlite::params![market_id])?;
    let mut roles = Vec::new();
    while let Some(row) = rows.next()? {
        roles.push(AaveContractRoleRow {
            name: row.get(0)?,
            revision: row.get(1)?,
            address: row.get(2)?,
        });
    }
    Ok(roles)
}

/// The market's user rows for `addresses`, windowed to the bind-parameter cap.
#[cfg(any(test, feature = "writer"))]
fn seed_user_rows(
    conn: &Connection,
    market_id: i64,
    addresses: &[String],
) -> Result<Vec<AaveSeedUserRow>, DbError> {
    let mut users = Vec::new();
    for slice in address_windows(addresses) {
        let placeholders = placeholders(slice.len());
        let sql = format!(
            "SELECT id, address, gho_discount, stk_aave_balance FROM aave_v3_users \
             WHERE market_id = ?1 AND address IN ({placeholders})"
        );
        let mut statement = conn.prepare(&sql)?;
        let mut rows = statement.query(binds(&market_id, slice).as_slice())?;
        while let Some(row) = rows.next()? {
            users.push(AaveSeedUserRow {
                id: row.get(0)?,
                address: row.get(1)?,
                gho_discount: row.get(2)?,
                stk_aave_balance: row.get(3)?,
            });
        }
    }
    Ok(users)
}

/// The market's position rows of one family for `addresses`, windowed to the
/// bind-parameter cap.
#[cfg(any(test, feature = "writer"))]
fn seed_position_rows(
    conn: &Connection,
    market_id: i64,
    position: ScaledTokenPosition,
    addresses: &[String],
) -> Result<Vec<AaveSeedPositionRow>, DbError> {
    let table = position.table();
    let mut positions = Vec::new();
    for slice in address_windows(addresses) {
        let placeholders = placeholders(slice.len());
        let sql = format!(
            "SELECT p.id, p.user_id, p.asset_id, p.balance, p.last_index \
             FROM {table} p \
             JOIN aave_v3_users u ON u.id = p.user_id \
             WHERE u.market_id = ?1 AND u.address IN ({placeholders})"
        );
        let mut statement = conn.prepare(&sql)?;
        let mut rows = statement.query(binds(&market_id, slice).as_slice())?;
        while let Some(row) = rows.next()? {
            positions.push(AaveSeedPositionRow {
                id: row.get(0)?,
                user_id: row.get(1)?,
                asset_id: row.get(2)?,
                balance: row.get(3)?,
                last_index: row.get(4)?,
            });
        }
    }
    Ok(positions)
}

/// The market's user collateral config rows for `addresses`, windowed to the
/// bind-parameter cap.
#[cfg(any(test, feature = "writer"))]
fn seed_collateral_config_rows(
    conn: &Connection,
    market_id: i64,
    addresses: &[String],
) -> Result<Vec<AaveCollateralConfigRow>, DbError> {
    let mut configs = Vec::new();
    for slice in address_windows(addresses) {
        let placeholders = placeholders(slice.len());
        let sql = format!(
            "SELECT cc.user_id, cc.asset_id, cc.id \
             FROM aave_v3_user_collateral_configs cc \
             JOIN aave_v3_users u ON u.id = cc.user_id \
             WHERE u.market_id = ?1 AND u.address IN ({placeholders})"
        );
        let mut statement = conn.prepare(&sql)?;
        let mut rows = statement.query(binds(&market_id, slice).as_slice())?;
        while let Some(row) = rows.next()? {
            configs.push(AaveCollateralConfigRow {
                user_id: row.get(0)?,
                asset_id: row.get(1)?,
                id: row.get(2)?,
            });
        }
    }
    Ok(configs)
}

/// Intern one user row by `(market_id, address)`: get-or-create with the row
/// defaults the resolution's own get-or-create writes.
#[cfg(any(test, feature = "writer"))]
fn seed_user_insert(conn: &Connection, market_id: i64, address: &str) -> Result<i64, DbError> {
    DegenbotDb::get_or_create_user_on_conn(conn, market_id, address, 0)
}

/// Intern one position row for `(user_id, asset_id)`.
#[cfg(any(test, feature = "writer"))]
fn seed_position_insert(
    conn: &Connection,
    position: ScaledTokenPosition,
    user_id: i64,
    asset_id: i64,
) -> Result<i64, DbError> {
    match position {
        ScaledTokenPosition::Collateral => {
            DegenbotDb::get_or_create_collateral_position_on_conn(conn, user_id, asset_id)
        }
        ScaledTokenPosition::Debt => {
            DegenbotDb::get_or_create_debt_position_on_conn(conn, user_id, asset_id)
        }
    }
}

/// The address-list windows one read may bind: every window plus its one market
/// id stays inside the bind-parameter ceiling. An empty list yields no window at
/// all, so an empty demand set issues no statement.
#[cfg(any(test, feature = "writer"))]
fn address_windows(addresses: &[String]) -> impl Iterator<Item = &[String]> {
    (0..addresses.len())
        .step_by(SQLITE_MAX_VARIABLES - 1)
        .map(move |start| {
            let end = usize::min(start + SQLITE_MAX_VARIABLES - 1, addresses.len());
            &addresses[start..end]
        })
}

#[cfg(any(test, feature = "writer"))]
fn placeholders(len: usize) -> String {
    vec!["?"; len].join(", ")
}

#[cfg(any(test, feature = "writer"))]
fn binds<'a>(market_id: &'a i64, slice: &'a [String]) -> Vec<&'a dyn rusqlite::ToSql> {
    let mut bind: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(slice.len() + 1);
    bind.push(market_id);
    for address in slice {
        bind.push(address);
    }
    bind
}
