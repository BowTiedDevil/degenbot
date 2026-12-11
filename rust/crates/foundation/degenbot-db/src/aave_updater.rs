//! The Aave updater's handle: [`AaveUpdaterDb`].
//!
//! One handle owns the ONE connection a caller's Aave work runs on, and exposes
//! nothing else. Its production constructor (`open`) opens the file for writes
//! and its diagnostic constructor (`open_read_only`) opens it read-only (see
//! below); its fixture constructor (`borrow_fixture`, the `sql-ledger` lane)
//! borrows the write-capable handle a capture suite armed with the statement
//! ledger
//! (`LedgerDb::db`), so a replayed cassette records exactly the statements the
//! run itself issues.
//!
//! The write capability is the borrowed one: [`crate::sync::CatchUpWriter`]
//! holds this handle for its whole lifetime and takes the connection's lock only
//! inside its own synchronous windows — acquisition, each preparation phase,
//! each chunk commit, and the terminal stop. A caller therefore never spells a
//! lock, a connection, or a transaction to drive a run.
//!
//! # What the handle deliberately has no door to
//!
//! ```compile_fail
//! use degenbot_db::aave_updater::AaveUpdaterDb;
//!
//! fn connection(handle: &AaveUpdaterDb<'_>) -> &rusqlite::Connection {
//!     handle.connection()
//! }
//! ```
//!
//! ```compile_fail
//! use degenbot_db::aave_updater::AaveUpdaterDb;
//!
//! fn lock(handle: &AaveUpdaterDb<'_>) {
//!     let _guard = handle.lock();
//! }
//! ```
//!
//! ```compile_fail
//! use degenbot_db::aave_updater::AaveUpdaterDb;
//!
//! fn execute(handle: &AaveUpdaterDb<'_>) {
//!     handle.execute("DELETE FROM aave_v3_markets", []);
//! }
//! ```
//!
//! The refusals above name absent methods rather than absent types: the
//! constructors and the typed doors this module documents are the whole
//! surface.
//!
//! # The diagnostic door
//!
//! A committed database is also verified outside a run: a post-commit check
//! loads one market's rows and compares them against chain truth at an anchor
//! its caller chose, with no run, no fence, and no `Observation` involved
//! (ADR-112 M1.8i). [`AaveUpdaterDb::open_read_only`] opens this same handle over
//! a read-only connection, and [`AaveUpdaterDb::verification`] runs that load
//! inside ONE `SQLite` read transaction, handing the closure an
//! [`AaveVerificationTx`] — the rows, and no transaction. The door rolls the
//! transaction back before it returns, so the chain reads that follow run with
//! no connection held and no snapshot pinned.

use std::path::{Path, PathBuf};

use parking_lot::MutexGuard;
use rusqlite::Connection;

use crate::aave::AaveGhoAsset;
use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::migrate::SchemaState;
use crate::rows::{AaveV3ContractRow, AaveV3MarketRow};
#[cfg(any(test, feature = "writer"))]
use crate::schema::ScaledTokenPosition;
use crate::sync::error::SyncError;
use crate::sync::fence::PreviewGuard;
use crate::sync::identity::ProjectionId;
use crate::sync::registry::{DiagnosticWrite, RunRecord, RunRegistry};
use crate::sync::{retained_anchors_between, RecoveryPlanError, RetainedAnchor};
#[cfg(any(test, feature = "writer"))]
use crate::write::{AaveGhoDiscountHolderRow, AaveStkAaveHolderRow, AaveVerificationPositionRow};

/// Where the handle's connection comes from.
enum AaveUpdaterConnection<'db> {
    /// A connection this handle opened and owns.
    Owned(DegenbotDb),
    /// The fixture lane's borrowed write handle, whose statement ledger (when
    /// the caller armed one) records every statement this handle issues.
    #[cfg_attr(
        not(feature = "sql-ledger"),
        expect(dead_code, reason = "the fixture borrow is the sql-ledger lane's door")
    )]
    Fixture(&'db DegenbotDb),
}

/// A run's write handle, or a diagnostic's read-only handle.
///
/// See this module's documentation for the three constructors and the doors
/// that do not exist.
pub struct AaveUpdaterDb<'db> {
    connection: AaveUpdaterConnection<'db>,
    database: Option<PathBuf>,
}

impl std::fmt::Debug for AaveUpdaterDb<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AaveUpdaterDb")
            .field("database", &self.database)
            .finish_non_exhaustive()
    }
}

// With sql-ledger off no method names 'db, so clippy suggests eliding it;
// borrow_fixture (gated) needs the name to tie the handle to the db's lifetime.
#[cfg_attr(not(feature = "sql-ledger"), expect(clippy::elidable_lifetime_names))]
impl<'db> AaveUpdaterDb<'db> {
    /// Open `path` for writes and wrap it as the run's handle.
    ///
    /// The open is [`DegenbotDb::open_for_writes`]: the same concurrency PRAGMAs
    /// and the same schema gate as every other open, with `query_only` never
    /// set.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a PRAGMA/DDL failure, [`DbError::UnrecognizedSchema`]
    /// for a file this binary will not write, [`DbError::MigrationRequired`] when
    /// the file is behind the binary, and [`DbError::SchemaAhead`] when it is
    /// ahead.
    ///
    /// ```no_run
    /// use std::path::Path;
    ///
    /// use degenbot_db::aave_updater::AaveUpdaterDb;
    ///
    /// fn open(path: &Path) -> Result<AaveUpdaterDb<'static>, degenbot_db::DbError> {
    ///     let (handle, _state) = AaveUpdaterDb::open(path)?;
    ///     Ok(handle)
    /// }
    /// ```
    #[cfg(any(test, feature = "writer"))]
    pub fn open(path: &Path) -> Result<(Self, SchemaState), DbError> {
        let (db, state) = DegenbotDb::open_for_writes(path)?;
        let database = db.main_database_file();
        Ok((
            Self {
                connection: AaveUpdaterConnection::Owned(db),
                database,
            },
            state,
        ))
    }

    /// Open `path` read-only and wrap it as a diagnostic handle.
    ///
    /// The open is [`DegenbotDb::open`]: the same concurrency PRAGMAs and the
    /// same schema gate as every other open, with `query_only=on` set. This is
    /// the handle a post-commit verification reads through — it judges committed
    /// state, so it writes nothing and takes no run.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a PRAGMA/DDL failure and
    /// [`DbError::UnrecognizedSchema`] for a file this binary will not read.
    pub fn open_read_only(path: &Path) -> Result<(Self, SchemaState), DbError> {
        let (db, state) = DegenbotDb::open(path)?;
        let database = db.main_database_file();
        Ok((
            Self {
                connection: AaveUpdaterConnection::Owned(db),
                database,
            },
            state,
        ))
    }

    /// Borrow a fixture lane's write-capable [`DegenbotDb`] (`FixtureDb::handle`)
    /// as the run's handle: the fixture constructor.
    ///
    /// A recorded cassette is captured through a
    /// [`LedgerDb`][crate::sql_ledger::LedgerDb] whose `db()` this handle
    /// borrows, so the capture's statement ledger is the run's own SQL and
    /// nothing re-opens the file behind it. Compiled only under `sql-ledger`: no
    /// production build carries a way to run the updater over a caller's handle.
    #[cfg(feature = "sql-ledger")]
    #[must_use]
    pub fn borrow_fixture(db: &'db DegenbotDb) -> Self {
        Self {
            connection: AaveUpdaterConnection::Fixture(db),
            database: db.main_database_file(),
        }
    }

    /// The database file this handle writes: a write through it reaches that
    /// file and no other, or `None` for an in-memory handle.
    #[must_use]
    pub fn main_database_file(&self) -> Option<&Path> {
        self.database.as_deref()
    }

    /// The market row `market_id` names, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_aave_market_row_on_conn`].
    pub fn fetch_aave_market_row(
        &self,
        market_id: i64,
    ) -> Result<Option<AaveV3MarketRow>, DbError> {
        DegenbotDb::fetch_aave_market_row_on_conn(&self.lock(), market_id)
    }

    /// The market's tracked contract rows, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_aave_contracts_on_conn`].
    pub fn fetch_aave_contracts(&self, market_id: i64) -> Result<Vec<AaveV3ContractRow>, DbError> {
        DegenbotDb::fetch_aave_contracts_on_conn(&self.lock(), market_id)
    }

    /// The chain's scaled-token addresses, read through this handle.
    ///
    /// A one-fact read is one statement, so it needs no window of its own; the
    /// composition a run's first fetch plan spends is
    /// [`Self::fetch_aave_fetch_spec_rows`], which owns that one snapshot.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_aave_scaled_token_addresses_on_conn`].
    pub fn fetch_aave_scaled_token_addresses(&self, chain_id: i64) -> Result<Vec<String>, DbError> {
        DegenbotDb::fetch_aave_scaled_token_addresses_on_conn(&self.lock(), chain_id)
    }

    /// The chain's GHO row, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_aave_gho_asset_on_conn`].
    pub fn fetch_aave_gho_asset(&self, chain_id: i64) -> Result<Option<AaveGhoAsset>, DbError> {
        DegenbotDb::fetch_aave_gho_asset_on_conn(&self.lock(), chain_id)
    }

    /// The run-start fetch-spec rows — the market's tracked contract roles and
    /// the chain facts above — from ONE transaction on this handle's connection.
    ///
    /// The spec a run fetches its first chunk against is one composition: the
    /// `POOL`/`POOL_CONFIGURATOR`/`POOL_ADDRESS_PROVIDER`/`PRICE_ORACLE`
    /// rows, the scaled-token set, and the GHO row name one market state. Read
    /// through separate doors they are facts from separate instants, and a
    /// bootstrap that interns a contract between two of them would build a spec
    /// from before and after one write.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the window cannot be taken, a query fails, or
    /// the rollback fails, and [`DbError::MissingRow`] when the chain's GHO
    /// row has lost the token it resolves through.
    pub fn fetch_aave_fetch_spec_rows(
        &self,
        market_id: i64,
        chain_id: i64,
    ) -> Result<AaveFetchSpecRows, DbError> {
        self.read_snapshot(|connection| {
            Ok(AaveFetchSpecRows {
                contracts: DegenbotDb::fetch_aave_contracts_on_conn(connection, market_id)?,
                scaled_token_addresses: DegenbotDb::fetch_aave_scaled_token_addresses_on_conn(
                    connection, chain_id,
                )?,
                gho_asset: DegenbotDb::fetch_aave_gho_asset_on_conn(connection, chain_id)?,
            })
        })
    }

    /// The retained continuous recovery positions this market states inside
    /// `[floor, ceiling]`, deepest first: the staircase a runtime reorg recovery
    /// walks, comparing each position against a canonical header acquired outside
    /// the database.
    ///
    /// The read is one statement grouping the market's frames and checkpoints; it
    /// opens no transaction and holds this handle's lock only for that statement,
    /// so the recovery re-proves every row it uses inside its own fenced
    /// transaction before it writes anything.
    ///
    /// # Errors
    ///
    /// See [`retained_anchors_between`]: a stored height or hash that does not
    /// decode, and a read that fails.
    pub fn retained_recovery_anchors(
        &self,
        market_id: i64,
        ceiling: u64,
        floor: u64,
    ) -> Result<Vec<RetainedAnchor>, RecoveryPlanError> {
        let connection = self.lock();
        retained_anchors_between(&connection, market_id, ceiling, floor)
    }

    /// The registry's current record of `projection`, read through this handle.
    ///
    /// The run reads its predecessor here before it acquires any guard: an
    /// advisory preview refusal is a registry event, so it needs the record the
    /// refusal names as its predecessor.
    ///
    /// # Errors
    ///
    /// See [`RunRegistry::load`].
    pub fn run_record(
        &self,
        registry: &RunRegistry,
        projection: &ProjectionId,
    ) -> Result<Option<RunRecord>, SyncError> {
        let conn = self.connection.lock();
        registry.load_record_on(&conn, projection)
    }

    /// Record one run-less diagnostic through this handle, under the preview
    /// scope `guard` holds.
    ///
    /// # Errors
    ///
    /// See [`RunRegistry::record_diagnostic`].
    pub fn record_diagnostic(
        &self,
        registry: &RunRegistry,
        guard: &PreviewGuard,
        write: DiagnosticWrite,
    ) -> Result<(), SyncError> {
        let mut conn = self.connection.lock();
        registry
            .record_diagnostic_on(&mut conn, guard, write)
            .map(|_record| ())
    }

    /// Run one verification read over `read`: one `SQLite` read transaction on
    /// this handle's connection, minted only for that closure.
    ///
    /// The transaction is deferred, so the closure's first read establishes the
    /// snapshot every later read of it sees — a touched-position load and a
    /// market-wide truth load cannot straddle two instants. It is rolled back
    /// when the closure returns, so no caller holds a transaction, or this
    /// connection, across the chain reads it issues afterwards.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the transaction cannot be taken, a read inside
    /// the closure fails, or the rollback fails.
    #[cfg(any(test, feature = "writer"))]
    pub fn verification<R>(
        &self,
        read: impl FnOnce(&AaveVerificationTx<'_>) -> Result<R, DbError>,
    ) -> Result<R, DbError> {
        self.read_snapshot(|connection| {
            read(&AaveVerificationTx {
                transaction: connection,
            })
        })
    }

    /// Run `read` inside ONE deferred `SQLite` read transaction on this handle's
    /// connection: the frame every multi-query read on this handle composes.
    ///
    /// The transaction is deferred, so the closure's first read establishes the
    /// snapshot every later read of it sees, and it is rolled back before this
    /// frame returns — a caller holds no transaction, connection, or snapshot
    /// afterwards. The frame is crate-private: the public doors that compose it
    /// ([`crate::aave_diagnostics`], [`Self::verification`], and the
    /// fetch-spec composition [`Self::fetch_aave_fetch_spec_rows`]) answer
    /// values.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the transaction cannot be taken, a read inside
    /// the closure fails, or the rollback fails.
    pub(crate) fn read_snapshot<R>(
        &self,
        read: impl FnOnce(&Connection) -> Result<R, DbError>,
    ) -> Result<R, DbError> {
        let connection = self.lock();
        let transaction = connection.unchecked_transaction()?;
        let value = read(&transaction)?;
        transaction.rollback()?;
        Ok(value)
    }

    /// Delete every zero-balance collateral + debt position of `market_id`'s
    /// users: ONE transaction on this handle's write connection, committed when
    /// the sweep succeeds and rolled back when it does not.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the transaction cannot be taken, a DELETE fails,
    /// or the commit fails.
    #[cfg(any(test, feature = "writer"))]
    pub fn cleanup_zero_balance_positions(&self, market_id: i64) -> Result<(), DbError> {
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        DegenbotDb::cleanup_zero_balance_positions_on_conn(&transaction, market_id)?;
        transaction.commit()?;
        Ok(())
    }

    /// The handle's write connection, for this crate's own capabilities only:
    /// [`crate::sync::CatchUpWriter`] takes it inside each of its synchronous
    /// windows, and nothing outside this crate can name it.
    pub(crate) fn lock(&self) -> MutexGuard<'_, Connection> {
        self.connection.lock()
    }
}

/// The run-start fetch-spec rows — a market's tracked contract roles and the
/// chain facts those roles are fetched against — read in one snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveFetchSpecRows {
    contracts: Vec<AaveV3ContractRow>,
    scaled_token_addresses: Vec<String>,
    gho_asset: Option<AaveGhoAsset>,
}

impl AaveFetchSpecRows {
    /// The market's tracked contract rows, unfiltered.
    #[must_use]
    pub fn contracts(&self) -> &[AaveV3ContractRow] {
        &self.contracts
    }

    /// The chain's aToken + vToken addresses, in the query's own order, as the
    /// raw read stores them.
    #[must_use]
    pub fn scaled_token_addresses(&self) -> &[String] {
        &self.scaled_token_addresses
    }

    /// The chain's GHO row, or `None` for a chain without GHO.
    #[must_use]
    pub const fn gho_asset(&self) -> Option<&AaveGhoAsset> {
        self.gho_asset.as_ref()
    }
}

/// One Aave verification read: the typed view over the single read transaction
/// [`AaveUpdaterDb::verification`] opens for it.
///
/// The value is minted only inside that door, over a transaction the door owns
/// and rolls back, so a post-commit verification loads the rows it will judge
/// and can commit nothing, move no cursor, and issue no chain read of its own.
/// Its doors are the verification read set a chunk's comparison reads through
/// [`AaveChunkApply`](crate::sync::AaveChunkApply) and
/// [`AavePreparationTx`](crate::sync::AavePreparationTx): the same SQL bodies,
/// so a post-commit verification and a pre-commit comparison read one statement
/// each by construction.
///
/// # What the value deliberately has no door to
///
/// ```compile_fail
/// use degenbot_db::aave_updater::AaveVerificationTx;
///
/// fn connection(tx: &AaveVerificationTx<'_>) -> &rusqlite::Connection {
///     tx.connection()
/// }
/// ```
///
/// ```compile_fail
/// use degenbot_db::aave_updater::AaveVerificationTx;
///
/// fn commit(tx: &AaveVerificationTx<'_>) {
///     tx.commit();
/// }
/// ```
///
/// ```compile_fail
/// use degenbot_db::aave_updater::AaveVerificationTx;
///
/// fn mint(connection: &rusqlite::Connection) -> AaveVerificationTx<'_> {
///     AaveVerificationTx { transaction: connection }
/// }
/// ```
///
/// The refusals above name absent methods and a private field rather than
/// absent types: the handle's door is the only way in.
#[derive(Debug)]
pub struct AaveVerificationTx<'tx> {
    transaction: &'tx Connection,
}

// The GHO row read is the read substrate's rather than the writer's, so a
// read-only build keeps this door beside the type.
impl AaveVerificationTx<'_> {
    /// The chain's GHO row, read inside this verification transaction.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_aave_gho_asset_on_conn`].
    pub fn gho_asset(&self, chain_id: i64) -> Result<Option<AaveGhoAsset>, DbError> {
        DegenbotDb::fetch_aave_gho_asset_on_conn(self.transaction, chain_id)
    }
}

// Every door below is the write substrate's, so a read-only build keeps this
// type and compiles only the reads its own build has.
#[cfg(any(test, feature = "writer"))]
impl AaveVerificationTx<'_> {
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
    ) -> Result<Vec<AaveVerificationPositionRow>, DbError> {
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
    ) -> Result<Vec<AaveStkAaveHolderRow>, DbError> {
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
    ) -> Result<Vec<AaveGhoDiscountHolderRow>, DbError> {
        DegenbotDb::gho_discount_holder_rows_on_conn(
            self.transaction,
            market_id,
            v_token_id,
            user_addresses,
        )
    }
}

impl AaveUpdaterConnection<'_> {
    fn db(&self) -> &DegenbotDb {
        match self {
            Self::Owned(db) => db,
            Self::Fixture(db) => db,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.db().lock()
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The statement ledger is one process-global slot, and cargo runs this
    /// binary's tests as threads of one process: a ledger test holds this guard
    /// for its whole session instead of racing a sibling into `LedgerArmed`.
    #[cfg(feature = "sql-ledger")]
    fn ledger_session() -> std::sync::MutexGuard<'static, ()> {
        static LEDGER_SESSION: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LEDGER_SESSION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn an_owned_handle_names_the_file_it_writes_and_reads_that_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("updater.db");
        let (handle, _state) = AaveUpdaterDb::open(&path).unwrap();

        assert_eq!(
            handle.main_database_file(),
            Some(path.canonicalize().unwrap().as_path()),
            "the handle names the file a write through it reaches"
        );
        handle
            .lock()
            .execute(
                "INSERT INTO aave_v3_markets \
                 (id, chain_id, name, active, last_update_block, cursor_origin) \
                 VALUES (1, 1, 'market', 1, NULL, 'cold_boot')",
                [],
            )
            .unwrap();
        let market = handle.fetch_aave_market_row(1).unwrap().unwrap();
        assert_eq!(market.id, 1);
        assert_eq!(handle.fetch_aave_contracts(1).unwrap(), []);
        assert_eq!(
            handle.fetch_aave_scaled_token_addresses(1).unwrap().len(),
            0
        );
        assert!(handle.fetch_aave_gho_asset(1).unwrap().is_none());
    }

    #[cfg(feature = "sql-ledger")]
    #[test]
    fn an_in_memory_handle_names_no_file() {
        let (db, _state) = DegenbotDb::open_in_memory_for_writes().unwrap();
        let handle = AaveUpdaterDb::borrow_fixture(&db);
        assert_eq!(handle.main_database_file(), None);
    }

    /// The fixture borrow is the capture suite's shape: a statement this handle
    /// issues is a statement the armed ledger recorded, because both name the
    /// one instrumented connection.
    #[cfg(feature = "sql-ledger")]
    #[test]
    fn a_fixture_borrow_writes_through_the_armed_ledger_connection() {
        let _session = ledger_session();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("capture.db");
        let (ledger, _state) = crate::sql_ledger::LedgerDb::open_for_writes(&path).unwrap();
        let handle = AaveUpdaterDb::borrow_fixture(ledger.db());

        handle
            .lock()
            .execute(
                "INSERT INTO aave_v3_markets \
                 (id, chain_id, name, active, last_update_block, cursor_origin) \
                 VALUES (7, 1, 'market', 1, NULL, 'cold_boot')",
                [],
            )
            .unwrap();

        let recorded = ledger.records().unwrap();
        assert!(
            recorded
                .iter()
                .any(|record| record.normalized_sql.contains("aave_v3_markets")),
            "the borrowed handle's statement is the ledger's: {recorded:?}"
        );
        assert_eq!(handle.fetch_aave_market_row(7).unwrap().unwrap().id, 7);
    }

    /// The fetch-spec door is ONE window: the market's contract rows, the
    /// chain's scaled-token set, and its GHO row are read inside one deferred
    /// transaction the door rolls back, so a run's first fetch plan cannot be
    /// composed from two instants.
    #[cfg(feature = "sql-ledger")]
    #[test]
    fn the_fetch_spec_door_reads_its_rows_in_one_window() {
        let _session = ledger_session();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fetch-spec.db");
        seed_two_markets(&path);
        {
            let (db, _state) = DegenbotDb::open_for_writes(&path).unwrap();
            db.lock()
                .execute(
                    "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
                     VALUES (1, 1, 'POOL', '0x0000000000000000000000000000000000000009', 1)",
                    [],
                )
                .unwrap();
        }
        let (ledger, _state) = crate::sql_ledger::LedgerDb::open_for_writes(&path).unwrap();
        let handle = AaveUpdaterDb::borrow_fixture(ledger.db());

        let before = ledger.records().unwrap().len();
        let rows = handle.fetch_aave_fetch_spec_rows(1, 1).unwrap();
        let recorded = ledger.records().unwrap();
        let window: Vec<&str> = recorded[before..]
            .iter()
            .map(|record| record.normalized_sql.as_str())
            .collect();

        assert_eq!(window.len(), 5, "one window around three reads: {window:?}");
        assert_eq!(
            window[0], "BEGIN DEFERRED",
            "the window opens before the first read"
        );
        assert!(
            window[1].contains("aave_v3_contracts"),
            "the market's contract rows: {window:?}"
        );
        assert!(
            window[2].contains("aave_v3_assets"),
            "the chain's scaled-token set: {window:?}"
        );
        assert!(
            window[3].contains("aave_gho_tokens"),
            "the chain's GHO row: {window:?}"
        );
        assert_eq!(
            window[4], "ROLLBACK",
            "the door releases the window it opened"
        );

        assert_eq!(rows.contracts().len(), 1);
        assert_eq!(rows.contracts()[0].name, "POOL");
        assert_eq!(
            rows.scaled_token_addresses(),
            handle
                .fetch_aave_scaled_token_addresses(1)
                .unwrap()
                .as_slice(),
            "the snapshot's token set is the one-fact read's"
        );
        assert_eq!(
            rows.gho_asset(),
            handle.fetch_aave_gho_asset(1).unwrap().as_ref(),
            "the snapshot's GHO row is the one-fact read's"
        );
    }

    /// Two markets on one file: market 1 holds one funded collateral position,
    /// one zero-balance collateral position, one zero-balance debt position and
    /// one funded debt position; market 2 holds a zero-balance collateral
    /// position that is not market 1's to sweep.
    fn seed_two_markets(path: &Path) {
        let (db, _state) = DegenbotDb::open_for_writes(path).unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_markets \
             (id, chain_id, name, active, last_update_block, cursor_origin) \
             VALUES (1, 1, 'market', 1, NULL, 'cold_boot'), \
                    (2, 1, 'other', 1, NULL, 'cold_boot')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES \
             (1, 1, '0x0000000000000000000000000000000000000001'), \
             (2, 1, '0x0000000000000000000000000000000000000002'), \
             (3, 1, '0x0000000000000000000000000000000000000003')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_assets \
             (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
              v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
              borrow_index, borrow_rate) \
             VALUES (1, 1, 1, 2, 1, 3, 1, '0', '0', '0', '0')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_users \
             (id, market_id, address, e_mode, gho_discount, stk_aave_balance, \
              isolation_mode_collateral_asset_id, isolation_mode_debt) \
             VALUES (1, 1, '0x1111111111111111111111111111111111111111', 0, 0, NULL, NULL, '0'), \
                    (2, 2, '0x2222222222222222222222222222222222222222', 0, 0, NULL, NULL, '0'), \
                    (3, 1, '0x3333333333333333333333333333333333333333', 0, 0, NULL, NULL, '0')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_collateral_positions \
             (id, user_id, asset_id, balance, last_index) \
             VALUES (1, 1, 1, '1000', NULL), (2, 3, 1, '0', NULL), (3, 2, 1, '0', NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_debt_positions \
             (id, user_id, asset_id, balance, last_index) \
             VALUES (10, 3, 1, '0', NULL), (11, 1, 1, '7', NULL)",
            [],
        )
        .unwrap();
    }

    /// The diagnostic handle loads the market's rows inside its one verification
    /// transaction, and a refused body releases it with the body's own error.
    #[test]
    fn a_read_only_handle_loads_verification_rows_inside_one_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("verify.db");
        seed_two_markets(&path);
        let (handle, _state) = AaveUpdaterDb::open_read_only(&path).unwrap();

        let rows = handle
            .verification(|tx| {
                tx.verification_position_rows(1, ScaledTokenPosition::Collateral, None)
            })
            .unwrap();
        assert_eq!(
            rows.iter().map(|row| row.position_id).collect::<Vec<_>>(),
            vec![1, 2],
            "the load answers the market's own rows, in row order: {rows:?}"
        );
        assert_eq!(rows[0].balance, "1000");

        let refused: Result<(), DbError> =
            handle.verification(|_tx| Err(DbError::Decode("the body refused the load".into())));
        assert!(
            matches!(refused, Err(DbError::Decode(message)) if message.contains("refused")),
            "a body's refusal reaches its caller unchanged"
        );
    }

    /// The cleanup door deletes exactly the market's zero-balance rows — the
    /// funded rows and every other market's rows are left standing.
    #[test]
    fn the_cleanup_door_deletes_exactly_the_markets_zero_balance_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cleanup.db");
        seed_two_markets(&path);
        let (read_only, _state) = AaveUpdaterDb::open_read_only(&path).unwrap();
        assert!(
            read_only.cleanup_zero_balance_positions(1).is_err(),
            "a read-only handle cannot take the sweep's write transaction"
        );
        let (handle, _state) = AaveUpdaterDb::open(&path).unwrap();

        handle.cleanup_zero_balance_positions(1).unwrap();

        let remaining: Vec<(String, i64)> = {
            let conn = DegenbotDb::open(&path).unwrap().0;
            let conn = conn.lock();
            let mut balance_rows: Vec<(String, i64)> = Vec::new();
            for table in ["aave_v3_collateral_positions", "aave_v3_debt_positions"] {
                let mut stmt = conn
                    .prepare(&format!("SELECT id, balance FROM {table} ORDER BY id"))
                    .unwrap();
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })
                    .unwrap();
                for row in rows {
                    let (id, balance) = row.unwrap();
                    balance_rows.push((balance, id));
                }
            }
            balance_rows
        };
        assert_eq!(
            remaining,
            vec![
                ("1000".to_string(), 1),
                ("0".to_string(), 3),
                ("7".to_string(), 11)
            ],
            "market 1's zero rows are gone; the funded rows and market 2's row stand"
        );
    }
}
