//! The Aave updater's write handle: [`AaveUpdaterDb`].
//!
//! One handle owns the ONE write connection an Aave forward-backfill run writes
//! through, and exposes nothing else. Its production constructor (`open`) opens
//! the file for writes; its fixture constructor (`borrow_fixture`, the
//! `sql-ledger` lane) borrows the write-capable handle a capture suite armed
//! with the statement ledger
//! (`LedgerDb::db`), so a replayed cassette records exactly the statements the
//! run itself issues.
//!
//! The write capability is the borrowed one: [`crate::sync::BackfillWriter`]
//! holds this handle for its whole lifetime and takes the connection's lock only
//! inside its own synchronous windows — acquisition, each preparation phase,
//! each chunk commit, and the terminal stop. A caller therefore never spells a
//! lock, a connection, or a transaction to drive a backfill.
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

use std::path::{Path, PathBuf};

use parking_lot::MutexGuard;
use rusqlite::Connection;

use crate::aave::AaveGhoAsset;
use crate::connection::DegenbotDb;
use crate::error::DbError;
#[cfg(any(test, feature = "writer"))]
use crate::migrate::SchemaState;
use crate::rows::{AaveV3ContractRow, AaveV3MarketRow};
use crate::sync::error::SyncError;
use crate::sync::fence::PreviewGuard;
use crate::sync::identity::ProjectionId;
use crate::sync::registry::{DiagnosticWrite, RunRecord, RunRegistry};

/// Where the handle's connection comes from.
enum AaveUpdaterConnection<'db> {
    /// A connection this handle opened and owns.
    #[cfg_attr(
        not(any(test, feature = "writer")),
        expect(
            dead_code,
            reason = "only open, the writer lane's door, constructs the owned variant"
        )
    )]
    Owned(DegenbotDb),
    /// The fixture lane's borrowed write handle, whose statement ledger (when
    /// the caller armed one) records every statement this handle issues.
    #[cfg_attr(
        not(feature = "sql-ledger"),
        expect(dead_code, reason = "the fixture borrow is the sql-ledger lane's door")
    )]
    Fixture(&'db DegenbotDb),
}

/// The write handle one Aave forward-backfill run writes through.
///
/// See this module's documentation for the two constructors and the doors that
/// do not exist.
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

    /// Borrow a write-capable [`DegenbotDb`] as the run's handle: the fixture
    /// lane's constructor.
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
    /// See [`DegenbotDb::fetch_aave_market_row`].
    pub fn fetch_aave_market_row(
        &self,
        market_id: i64,
    ) -> Result<Option<AaveV3MarketRow>, DbError> {
        self.db().fetch_aave_market_row(market_id)
    }

    /// The market's tracked contract rows, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_aave_contracts`].
    pub fn fetch_aave_contracts(&self, market_id: i64) -> Result<Vec<AaveV3ContractRow>, DbError> {
        self.db().fetch_aave_contracts(market_id)
    }

    /// The chain's scaled-token addresses, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_aave_scaled_token_addresses`].
    pub fn fetch_aave_scaled_token_addresses(&self, chain_id: i64) -> Result<Vec<String>, DbError> {
        self.db().fetch_aave_scaled_token_addresses(chain_id)
    }

    /// The chain's GHO row, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_aave_gho_asset`].
    pub fn fetch_aave_gho_asset(&self, chain_id: i64) -> Result<Option<AaveGhoAsset>, DbError> {
        self.db().fetch_aave_gho_asset(chain_id)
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
        registry.load(&conn, projection)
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
            .record_diagnostic(&mut conn, guard, write)
            .map(|_record| ())
    }

    /// The handle's write connection, for this crate's own capabilities only:
    /// [`crate::sync::BackfillWriter`] takes it inside each of its synchronous
    /// windows, and nothing outside this crate can name it.
    pub(crate) fn lock(&self) -> MutexGuard<'_, Connection> {
        self.connection.lock()
    }

    fn db(&self) -> &DegenbotDb {
        self.connection.db()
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
        assert!(handle.fetch_aave_contracts(1).unwrap().is_empty());
        assert!(handle
            .fetch_aave_scaled_token_addresses(1)
            .unwrap()
            .is_empty());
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
}
