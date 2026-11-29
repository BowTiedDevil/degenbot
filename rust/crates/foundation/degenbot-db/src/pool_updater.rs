//! The pool updater's write handle: [`PoolUpdaterDb`].
//!
//! One handle owns the ONE write connection a pool backfill run writes through,
//! and exposes nothing else. Its production constructor (`open`) opens the file
//! for writes; its fixture constructor (`borrow_fixture`, the `sql-ledger` lane)
//! borrows the write-capable handle a capture suite armed with the statement
//! ledger (`LedgerDb::db`), so a replayed cassette records exactly the
//! statements the run itself issues.
//!
//! The write capability is the borrowed one: [`crate::sync::PoolBackfillWriter`]
//! holds this handle for its whole lifetime and takes the connection's lock only
//! inside its own synchronous windows — acquisition, each chunk commit, and the
//! terminal stop. A caller therefore never spells a lock, a connection, or a
//! transaction to drive a pool chunk.
//!
//! # What the handle deliberately has no door to
//!
//! ```compile_fail
//! use degenbot_db::pool_updater::PoolUpdaterDb;
//!
//! fn connection(handle: &PoolUpdaterDb<'_>) -> &rusqlite::Connection {
//!     handle.connection()
//! }
//! ```
//!
//! ```compile_fail
//! use degenbot_db::pool_updater::PoolUpdaterDb;
//!
//! fn lock(handle: &PoolUpdaterDb<'_>) {
//!     let _guard = handle.lock();
//! }
//! ```
//!
//! ```compile_fail
//! use degenbot_db::pool_updater::PoolUpdaterDb;
//!
//! fn execute(handle: &PoolUpdaterDb<'_>) {
//!     handle.execute("DELETE FROM exchanges", []);
//! }
//! ```
//!
//! The refusals above name absent methods rather than absent types: the
//! constructors and the typed doors this module documents are the whole
//! surface.
//!
//! # Why the run's reads are doors too
//!
//! A pool chunk's SQL trace is one connection's trace: the read pass that plans
//! a chunk's liquidity maps and the pre-commit gate that compares them against
//! chain truth read the SAME connection the chunk commits through, so a replayed
//! cassette's statement ledger records one run's statements and no side channel.
//! The read doors below are that connection's typed read surface — each delegates
//! to the read-only `_on_conn` body the substrate already owns and takes the lock
//! only for the duration of that one synchronous read operation, so no read holds
//! the connection across an RPC. A door's operation is a synchronous read, not a
//! SQLite read transaction: the substrate's own bodies (the V3/V4 liquidity
//! computes among them) issue the statements they need inside that window and
//! commit nothing.

use std::path::{Path, PathBuf};

use alloy::primitives::Address;
use hashbrown::HashMap;
use parking_lot::MutexGuard;
use rusqlite::Connection;

use degenbot_math::concentrated_liquidity::liquidity_mapping::LiquidityAtTick;

use crate::connection::DegenbotDb;
use crate::error::DbError;
#[cfg(any(test, feature = "writer"))]
use crate::migrate::SchemaState;
use crate::rows::{ExchangeRow, LiquidityPoolRow};
use crate::sync::error::SyncError;
use crate::sync::fence::PreviewGuard;
use crate::sync::identity::ProjectionId;
use crate::sync::registry::{DiagnosticWrite, RunRecord, RunRegistry};
use crate::{ComputedLiquidityUpdate, LiquidityUpdateEvent, PoolUpdateState};

/// Where the handle's connection comes from.
enum PoolUpdaterConnection<'db> {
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

/// The write handle one pool backfill run writes through.
///
/// See this module's documentation for the two constructors and the doors that
/// do not exist.
pub struct PoolUpdaterDb<'db> {
    connection: PoolUpdaterConnection<'db>,
    database: Option<PathBuf>,
}

impl std::fmt::Debug for PoolUpdaterDb<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PoolUpdaterDb")
            .field("database", &self.database)
            .finish_non_exhaustive()
    }
}

impl<'db> PoolUpdaterDb<'db> {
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
    /// use degenbot_db::pool_updater::PoolUpdaterDb;
    ///
    /// fn open(path: &Path) -> Result<PoolUpdaterDb<'static>, degenbot_db::DbError> {
    ///     let (handle, _state) = PoolUpdaterDb::open(path)?;
    ///     Ok(handle)
    /// }
    /// ```
    #[cfg(any(test, feature = "writer"))]
    pub fn open(path: &Path) -> Result<(Self, SchemaState), DbError> {
        let (db, state) = DegenbotDb::open_for_writes(path)?;
        let database = db.main_database_file();
        Ok((
            Self {
                connection: PoolUpdaterConnection::Owned(db),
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
            connection: PoolUpdaterConnection::Fixture(db),
            database: db.main_database_file(),
        }
    }

    /// The database file this handle writes: a write through it reaches that
    /// file and no other, or `None` for an in-memory handle.
    #[must_use]
    pub fn main_database_file(&self) -> Option<&Path> {
        self.database.as_deref()
    }

    /// The chain's active exchange rows, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_active_exchanges_by_chain`].
    pub fn active_exchanges(&self, chain_id: i64) -> Result<Vec<ExchangeRow>, DbError> {
        self.db().fetch_active_exchanges_by_chain(chain_id)
    }

    /// The `pools` row at `address` on `chain`, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_pool_by_address_on_conn`].
    pub fn pool_by_address(
        &self,
        address: Address,
        chain: i64,
    ) -> Result<Option<LiquidityPoolRow>, DbError> {
        let conn = self.connection.lock();
        DegenbotDb::fetch_pool_by_address_on_conn(&conn, address, chain)
    }

    /// Every V3 pool address on `chain_id`, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_v3_pool_addresses_on_conn`].
    pub fn v3_pool_addresses(&self, chain_id: i64) -> Result<Vec<Address>, DbError> {
        let conn = self.connection.lock();
        DegenbotDb::fetch_v3_pool_addresses_on_conn(&conn, chain_id)
    }

    /// The V3 pool's updater state, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_v3_pool_update_state_on_conn`].
    pub fn v3_pool_update_state(
        &self,
        chain_id: i64,
        pool_address: &str,
    ) -> Result<Option<PoolUpdateState>, DbError> {
        let conn = self.connection.lock();
        DegenbotDb::fetch_v3_pool_update_state_on_conn(&conn, chain_id, pool_address)
    }

    /// The V3 pool's committed tick map at `block`, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_v3_liquidity_map_on_conn`].
    pub fn v3_liquidity_map(
        &self,
        pool_id: i64,
        block: u64,
    ) -> Result<HashMap<i32, LiquidityAtTick>, DbError> {
        let conn = self.connection.lock();
        DegenbotDb::fetch_v3_liquidity_map_on_conn(&conn, pool_id, block)
    }

    /// The V3 delta this chunk's events compute against the pool's committed
    /// state, read and computed through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::compute_v3_liquidity_update_on_conn`].
    pub fn v3_liquidity_update(
        &self,
        chain_id: i64,
        pool_address: &str,
        events: &[LiquidityUpdateEvent],
    ) -> Result<Option<ComputedLiquidityUpdate>, DbError> {
        let conn = self.connection.lock();
        DegenbotDb::compute_v3_liquidity_update_on_conn(&conn, chain_id, pool_address, events)
    }

    /// Every V4 `(pool_hash, PoolManager)` pair on `chain_id`, read through this
    /// handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_v4_pool_hashes_on_conn`].
    pub fn v4_pool_hashes(&self, chain_id: i64) -> Result<Vec<(String, Address)>, DbError> {
        let conn = self.connection.lock();
        DegenbotDb::fetch_v4_pool_hashes_on_conn(&conn, chain_id)
    }

    /// The V4 pool's updater state, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_v4_pool_update_state_on_conn`].
    pub fn v4_pool_update_state(
        &self,
        pool_hash: &str,
        pool_manager_chain: i64,
    ) -> Result<Option<PoolUpdateState>, DbError> {
        let conn = self.connection.lock();
        DegenbotDb::fetch_v4_pool_update_state_on_conn(&conn, pool_hash, pool_manager_chain)
    }

    /// The V4 pool's committed tick map at `block`, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_v4_liquidity_map_on_conn`].
    pub fn v4_liquidity_map(
        &self,
        managed_pool_id: i64,
        block: u64,
    ) -> Result<HashMap<i32, LiquidityAtTick>, DbError> {
        let conn = self.connection.lock();
        DegenbotDb::fetch_v4_liquidity_map_on_conn(&conn, managed_pool_id, block)
    }

    /// The V4 delta this chunk's events compute against the pool's committed
    /// state, read and computed through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::compute_v4_liquidity_update_on_conn`].
    pub fn v4_liquidity_update(
        &self,
        pool_hash: &str,
        pool_manager_chain: i64,
        events: &[LiquidityUpdateEvent],
    ) -> Result<Option<ComputedLiquidityUpdate>, DbError> {
        let conn = self.connection.lock();
        DegenbotDb::compute_v4_liquidity_update_on_conn(
            &conn,
            pool_hash,
            pool_manager_chain,
            events,
        )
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

    /// Record the run-less diagnostics a refused preview owes, through this
    /// handle, under the preview scope `guard` holds.
    ///
    /// # Errors
    ///
    /// See [`RunRegistry::record_diagnostics`].
    pub fn record_diagnostics(
        &self,
        registry: &RunRegistry,
        guard: &PreviewGuard,
        writes: &[DiagnosticWrite],
    ) -> Result<Vec<RunRecord>, SyncError> {
        let mut conn = self.connection.lock();
        registry.record_diagnostics(&mut conn, guard, writes)
    }

    /// The handle's write connection, for this crate's own capabilities only:
    /// [`crate::sync::PoolBackfillWriter`] takes it inside each of its
    /// synchronous windows, and nothing outside this crate can name it.
    pub(crate) fn lock(&self) -> MutexGuard<'_, Connection> {
        self.connection.lock()
    }

    fn db(&self) -> &DegenbotDb {
        self.connection.db()
    }
}

impl PoolUpdaterConnection<'_> {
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
        let (handle, _state) = PoolUpdaterDb::open(&path).unwrap();

        assert_eq!(
            handle.main_database_file(),
            Some(path.canonicalize().unwrap().as_path()),
            "the handle names the file a write through it reaches"
        );
        handle
            .lock()
            .execute(
                "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory) \
                 VALUES (?1, 1, 'uniswap_v2', 1, NULL, ?2)",
                rusqlite::params![1, format!("0x{:040x}", 1)],
            )
            .unwrap();
        let exchanges = handle.active_exchanges(1).unwrap();
        assert_eq!(exchanges.len(), 1);
        assert_eq!(exchanges[0].id, 1);
        assert!(handle.pool_by_address(Address::ZERO, 1).unwrap().is_none());
        assert!(handle.v3_pool_addresses(1).unwrap().is_empty());
        assert!(handle.v4_pool_hashes(1).unwrap().is_empty());
        assert!(handle.v3_pool_update_state(1, "0x0").unwrap().is_none());
        assert!(handle.v4_pool_update_state("0x0", 1).unwrap().is_none());
    }

    #[cfg(feature = "sql-ledger")]
    #[test]
    fn an_in_memory_handle_names_no_file() {
        let (db, _state) = DegenbotDb::open_in_memory_for_writes().unwrap();
        let handle = PoolUpdaterDb::borrow_fixture(&db);
        assert_eq!(handle.main_database_file(), None);
    }

    /// The fixture borrow is the capture suite's shape: a statement this handle
    /// issues is a statement the armed ledger recorded, because both name the
    /// one instrumented connection.
    #[cfg(feature = "sql-ledger")]
    #[test]
    fn a_fixture_borrow_writes_and_reads_through_the_armed_ledger_connection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("capture.db");
        let (ledger, _state) = crate::sql_ledger::LedgerDb::open_for_writes(&path).unwrap();
        let handle = PoolUpdaterDb::borrow_fixture(ledger.db());

        handle
            .lock()
            .execute(
                "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory) \
                 VALUES (?1, 1, 'uniswap_v2', 1, NULL, ?2)",
                rusqlite::params![7, format!("0x{:040x}", 7)],
            )
            .unwrap();
        assert_eq!(handle.active_exchanges(1).unwrap()[0].id, 7);

        let recorded = ledger.records().unwrap();
        assert!(
            recorded
                .iter()
                .any(|record| record.normalized_sql.contains("exchanges")),
            "the borrowed handle's statements are the ledger's: {recorded:?}"
        );
    }
}
