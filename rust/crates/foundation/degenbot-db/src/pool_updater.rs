//! The pool updater's write handle: [`PoolUpdaterDb`].
//!
//! One handle owns the ONE write connection a pool run writes through,
//! and exposes nothing else. Its production constructor (`open`) opens the file
//! for writes; its fixture constructor (`borrow_fixture`, the `sql-ledger` lane)
//! borrows the write-capable handle a capture suite armed with the statement
//! ledger (`LedgerDb::db`), so a replayed cassette records exactly the
//! statements the run itself issues.
//!
//! The write capability is the borrowed one: [`crate::sync::PoolChunkWriter`]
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
//!
//! # The diagnostic door
//!
//! A committed database is also inspected outside a run: `pool verify` compares
//! one pool's committed map against chain truth at an anchor its caller chose,
//! and a failed run reports the exchange cursors it left behind — no fence, no
//! run, and no `Observation` involved (ADR-112 M1.8j).
//! [`PoolUpdaterDb::open_read_only`] opens this same handle over a read-only
//! connection, [`PoolUpdaterDb::verification`] runs a caller's load inside ONE
//! `SQLite` read transaction, handing the closure a [`PoolDiagnosticTx`] — the
//! rows, and no transaction — and rolls that transaction back before it
//! returns, so the chain reads that follow run with no connection held and no
//! snapshot pinned. [`PoolUpdaterDb::exchange_resume_cursors`] is the same
//! frame around the operator-facing cursor snapshot.

use std::path::{Path, PathBuf};

use alloy::primitives::Address;
use hashbrown::HashMap;
use parking_lot::MutexGuard;
use rusqlite::Connection;

use degenbot_math::concentrated_liquidity::liquidity_mapping::LiquidityAtTick;

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::migrate::SchemaState;
use crate::read::ExchangeResumeState;
use crate::rows::{ExchangeRow, LiquidityPoolRow};
use crate::sync::error::SyncError;
use crate::sync::fence::PreviewGuard;
use crate::sync::identity::ProjectionId;
use crate::sync::registry::{DiagnosticWrite, RunRecord, RunRegistry};
use crate::verification::{self, VerificationPass, VerificationPassKind};
use crate::{ComputedLiquidityUpdate, LiquidityDelta, PoolUpdateState};

/// Where the handle's connection comes from.
enum PoolUpdaterConnection<'db> {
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

// With sql-ledger off no method names 'db, so clippy suggests eliding it;
// borrow_fixture (gated) needs the name to tie the handle to the db's lifetime.
#[cfg_attr(not(feature = "sql-ledger"), expect(clippy::elidable_lifetime_names))]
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

    /// Open `path` read-only and wrap it as a diagnostic handle.
    ///
    /// The open is [`DegenbotDb::open`]: the same concurrency PRAGMAs and the
    /// same schema gate as every other open, with `query_only=on` set. This is
    /// the handle a post-commit inspection reads through — it judges committed
    /// state, so it writes nothing, takes no fence, and knows no run.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a PRAGMA/DDL failure and
    /// [`DbError::UnrecognizedSchema`] for a file this binary will not read.
    ///
    /// ```no_run
    /// use std::path::Path;
    ///
    /// use degenbot_db::pool_updater::PoolUpdaterDb;
    ///
    /// fn open(path: &Path) -> Result<PoolUpdaterDb<'static>, degenbot_db::DbError> {
    ///     let (handle, _state) = PoolUpdaterDb::open_read_only(path)?;
    ///     Ok(handle)
    /// }
    /// ```
    pub fn open_read_only(path: &Path) -> Result<(Self, SchemaState), DbError> {
        let (db, state) = DegenbotDb::open(path)?;
        let database = db.main_database_file();
        Ok((
            Self {
                connection: PoolUpdaterConnection::Owned(db),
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

    /// Read the origin of every active exchange on the chain, keyed by exchange id.
    ///
    /// # Errors
    ///
    /// Returns a database query or column decode failure.
    pub fn active_exchange_cursor_origins(
        &self,
        chain_id: i64,
    ) -> Result<HashMap<i64, Option<String>>, DbError> {
        let conn = self.db().lock();
        let mut stmt = conn.prepare(
            "SELECT id, cursor_origin FROM exchanges WHERE chain_id = ?1 AND active = 1",
        )?;
        let rows = stmt.query_map([chain_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
        })?;
        Ok(rows.collect::<Result<HashMap<_, _>, rusqlite::Error>>()?)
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

    /// Every pool row on `chain_id` whose address is one of `addresses`, as
    /// `(address, exchange_id)` pairs, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_pool_owners_on_conn`].
    pub fn pool_owners(
        &self,
        chain_id: i64,
        addresses: &[Address],
    ) -> Result<Vec<(Address, i64)>, DbError> {
        if addresses.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.connection.lock();
        DegenbotDb::fetch_pool_owners_on_conn(&conn, chain_id, addresses)
    }

    /// The `(token0, token1)` pair the pool row at `address` on `chain` was created
    /// with, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_pool_tokens_on_conn`].
    pub fn pool_tokens(
        &self,
        address: Address,
        chain: i64,
    ) -> Result<Option<(Address, Address)>, DbError> {
        let conn = self.connection.lock();
        DegenbotDb::fetch_pool_tokens_on_conn(&conn, address, chain)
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
        events: &[LiquidityDelta],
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
        events: &[LiquidityDelta],
    ) -> Result<Option<ComputedLiquidityUpdate>, DbError> {
        let conn = self.connection.lock();
        DegenbotDb::compute_v4_liquidity_update_on_conn(
            &conn,
            pool_hash,
            pool_manager_chain,
            events,
        )
    }

    /// The chain's active exchanges' committed resume cursors, read through
    /// this handle in ONE read transaction.
    ///
    /// This is the operator-facing snapshot a failed run leaves: the committed
    /// `exchanges.last_update_block` of every active exchange on `chain_id`,
    /// ordered by name, with a `None` cursor for an exchange never updated.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the transaction cannot be taken, the read
    /// fails, or the rollback fails.
    pub fn exchange_resume_cursors(
        &self,
        chain_id: i64,
    ) -> Result<Vec<ExchangeResumeState>, DbError> {
        self.verification(|tx| tx.exchange_resume_cursors(chain_id))
    }

    /// Record one verification pass in its OWN transaction, returning the rowid
    /// it was written at (ADR-111 D13/D14).
    ///
    /// The pass's evidence is written before the run whose commit it protects
    /// and before the refusal a suspect map produces, so it is never rolled back
    /// with the chunk transaction it justified.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the transaction cannot be taken, the insert
    /// fails, or the commit fails; [`DbError::Decode`] when the pass states a
    /// block number the column cannot hold.
    pub fn record_verification_pass(&self, pass: &VerificationPass) -> Result<i64, DbError> {
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        let id = verification::record_on(&transaction, pass)?;
        transaction.commit()?;
        Ok(id)
    }

    /// The latest pass of `kind` this chain recorded, read through this handle in
    /// ONE read transaction.
    ///
    /// # Errors
    ///
    /// See [`PoolDiagnosticTx::latest_verification_pass`].
    pub fn latest_verification_pass(
        &self,
        chain_id: i64,
        kind: VerificationPassKind,
    ) -> Result<Option<VerificationPass>, DbError> {
        self.verification(|tx| tx.latest_verification_pass(chain_id, kind))
    }

    /// The trust mark this chain earned, read through this handle in ONE read
    /// transaction: the latest GREEN first-run pass over its inherited map, or
    /// `None` while that map has never read back (ADR-111 D13/Q16).
    ///
    /// This is the durable answer an operator checks: a previously advanced
    /// database is trustworthy from the pass this returns.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the read transaction cannot be taken, the read
    /// fails, or the rollback fails.
    pub fn trust_mark(&self, chain_id: i64) -> Result<Option<VerificationPass>, DbError> {
        self.verification(|tx| tx.trust_mark(chain_id))
    }

    /// Run one diagnostic read over `read`: one `SQLite` read transaction on
    /// this handle's connection, minted only for that closure.
    ///
    /// The transaction is deferred, so the closure's first read establishes the
    /// snapshot every later read of it sees — a pool's committed state and its
    /// full tick map cannot straddle two instants. It is rolled back when the
    /// closure returns, so no caller holds a transaction, or this connection,
    /// across the chain reads it issues afterwards.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the transaction cannot be taken, a read inside
    /// the closure fails, or the rollback fails.
    pub fn verification<R>(
        &self,
        read: impl FnOnce(&PoolDiagnosticTx<'_>) -> Result<R, DbError>,
    ) -> Result<R, DbError> {
        let connection = self.lock();
        let transaction = connection.unchecked_transaction()?;
        let value = read(&PoolDiagnosticTx {
            transaction: &transaction,
        })?;
        transaction.rollback()?;
        Ok(value)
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
        registry.record_diagnostics_on(&mut conn, guard, writes)
    }

    /// The handle's write connection, for this crate's own capabilities only:
    /// [`crate::sync::PoolChunkWriter`] takes it inside each of its
    /// synchronous windows, and nothing outside this crate can name it.
    pub(crate) fn lock(&self) -> MutexGuard<'_, Connection> {
        self.connection.lock()
    }

    fn db(&self) -> &DegenbotDb {
        self.connection.db()
    }
}

/// One pool's committed verification view: the updater state a verifier keys
/// its reads by, and the pool's full tick map read at that state's own
/// snapshot block.
///
/// [`PoolDiagnosticTx::v3_verification_state`] and its V4 twin mint it inside
/// the door's one read transaction, so the identity, the tick spacing, the
/// stamp, and every tick row are one snapshot: a map read at a different block
/// than the state names is unrepresentable.
#[derive(Debug, Clone)]
pub struct PoolVerificationState {
    /// The pool's committed updater state (identity, tick spacing, stamp).
    pub state: PoolUpdateState,
    /// The pool's full tick map at [`PoolUpdateState::snapshot_block`].
    pub liquidity: HashMap<i32, LiquidityAtTick>,
}

impl PoolVerificationState {
    /// The view as the update an on-chain-truth verifier compares.
    ///
    /// A diagnostic read names no applied event, so `last_event` is `None`:
    /// nothing here is about to be persisted.
    #[must_use]
    pub fn into_update(self) -> ComputedLiquidityUpdate {
        ComputedLiquidityUpdate {
            pool_id: self.state.pool_id,
            tick_spacing: self.state.tick_spacing,
            tick_data: self.liquidity,
            last_event: None,
        }
    }
}

/// One diagnostic read: the typed view over the single read transaction
/// [`PoolUpdaterDb::verification`] opens for it.
///
/// The value is minted only inside that door, over a transaction the door owns
/// and rolls back, so a post-commit inspection loads the rows it will judge and
/// can commit nothing, move no cursor, and issue no chain read of its own. Its
/// doors are the same `DegenbotDb::*_on_conn` bodies a chunk's
/// [`PoolChunkApply`](crate::sync::PoolChunkApply) reads, so a diagnostic read
/// and the writer-internal read name one statement each by construction.
///
/// # What the value deliberately has no door to
///
/// ```compile_fail
/// use degenbot_db::pool_updater::PoolDiagnosticTx;
///
/// fn connection(tx: &PoolDiagnosticTx<'_>) -> &rusqlite::Connection {
///     tx.connection()
/// }
/// ```
///
/// ```compile_fail
/// use degenbot_db::pool_updater::PoolDiagnosticTx;
///
/// fn commit(tx: &PoolDiagnosticTx<'_>) {
///     tx.commit();
/// }
/// ```
///
/// ```compile_fail
/// use degenbot_db::pool_updater::PoolDiagnosticTx;
///
/// fn mint(connection: &rusqlite::Connection) -> PoolDiagnosticTx<'_> {
///     PoolDiagnosticTx { transaction: connection }
/// }
/// ```
///
/// The refusals above name absent methods and a private field rather than
/// absent types: the handle's door is the only way in.
#[derive(Debug)]
pub struct PoolDiagnosticTx<'tx> {
    transaction: &'tx Connection,
}

impl PoolDiagnosticTx<'_> {
    /// The latest pass of `kind` recorded for `chain_id`, or `None` when the
    /// chain has none.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the query fails.
    pub fn latest_verification_pass(
        &self,
        chain_id: i64,
        kind: VerificationPassKind,
    ) -> Result<Option<VerificationPass>, DbError> {
        verification::latest_on(self.transaction, chain_id, kind)
    }

    /// The chain's trust mark: its latest GREEN first-run pass, or `None` while
    /// the inherited map has never read back.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the query fails.
    pub fn trust_mark(&self, chain_id: i64) -> Result<Option<VerificationPass>, DbError> {
        verification::trust_mark_on(self.transaction, chain_id)
    }

    /// The committed V3 pool's updater state and its full tick map, or `None`
    /// when `chain_id` holds no pool at `pool_address`.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure and [`DbError::Decode`] on a
    /// malformed column.
    pub fn v3_verification_state(
        &self,
        chain_id: i64,
        pool_address: &str,
    ) -> Result<Option<PoolVerificationState>, DbError> {
        let Some(state) = DegenbotDb::fetch_v3_pool_update_state_on_conn(
            self.transaction,
            chain_id,
            pool_address,
        )?
        else {
            return Ok(None);
        };
        let liquidity = DegenbotDb::fetch_v3_liquidity_map_on_conn(
            self.transaction,
            state.pool_id,
            state.snapshot_block(),
        )?;
        Ok(Some(PoolVerificationState { state, liquidity }))
    }

    /// The V4 twin of [`Self::v3_verification_state`]: the managed pool's
    /// state and its full map, keyed by its committed `pool_hash` text.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure and [`DbError::Decode`] on a
    /// malformed column.
    pub fn v4_verification_state(
        &self,
        pool_hash: &str,
        pool_manager_chain: i64,
    ) -> Result<Option<PoolVerificationState>, DbError> {
        let Some(state) = DegenbotDb::fetch_v4_pool_update_state_on_conn(
            self.transaction,
            pool_hash,
            pool_manager_chain,
        )?
        else {
            return Ok(None);
        };
        let liquidity = DegenbotDb::fetch_v4_liquidity_map_on_conn(
            self.transaction,
            state.pool_id,
            state.snapshot_block(),
        )?;
        Ok(Some(PoolVerificationState { state, liquidity }))
    }

    /// `chain_id`'s active exchanges' committed resume cursors, ordered by
    /// name.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure and [`DbError::Decode`] on a
    /// malformed column.
    pub fn exchange_resume_cursors(
        &self,
        chain_id: i64,
    ) -> Result<Vec<ExchangeResumeState>, DbError> {
        DegenbotDb::fetch_exchange_resume_states_on_conn(self.transaction, chain_id)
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
#[expect(clippy::unwrap_used, clippy::expect_used)]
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
        assert_eq!(handle.v3_pool_addresses(1).unwrap().len(), 0);
        assert_eq!(handle.v4_pool_hashes(1).unwrap(), []);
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

    /// The chain every diagnostic case below is scoped to.
    const CHAIN: i64 = 8453;

    /// The block the seeded pools' committed maps are stamped at.
    const SNAPSHOT_BLOCK: u64 = 21_000_000;

    fn tick(net: i64, gross: u64) -> LiquidityAtTick {
        LiquidityAtTick {
            liquidity_net: i128::from(net),
            liquidity_gross: alloy::primitives::U128::from(gross),
            block: 0,
        }
    }

    /// A file database holding one committed V3 pool (two positions, stamped)
    /// and one committed V4 pool (one position, stamped).
    struct Seeded {
        v3_key: String,
        v3_pool_id: i64,
        v4_hash: String,
        v4_pool_id: i64,
    }

    fn seed_verification_database(path: &Path) -> Seeded {
        use crate::discovery::{V3PoolRowInput, V4PoolRowInput};

        let (db, _state) = crate::fixture::FixtureDb::open_for_writes(path).unwrap();
        let factory = Address::repeat_byte(0xf1);
        let v3_exchange = db
            .upsert_exchange(CHAIN, "uniswap_v3", factory, None)
            .unwrap();
        let v3_pool = Address::repeat_byte(0x11);
        db.upsert_v3_pools(
            CHAIN,
            "uniswap_v3",
            v3_exchange.id,
            1_000_000,
            &[V3PoolRowInput {
                address: v3_pool,
                token0_address: Address::repeat_byte(0x22),
                token1_address: Address::repeat_byte(0x33),
                fee: 500,
                tick_spacing: 10,
            }],
        )
        .unwrap();
        let v3_key = v3_pool.to_checksum(None);
        let v3_pool_id = {
            let conn = db.lock();
            DegenbotDb::fetch_v3_pool_update_state_on_conn(&conn, CHAIN, &v3_key)
                .unwrap()
                .unwrap()
                .pool_id
        };
        let mut v3_ticks: HashMap<i32, LiquidityAtTick> = HashMap::new();
        v3_ticks.insert(-10, tick(1_000, 1_000));
        v3_ticks.insert(10, tick(-1_000, 1_000));
        db.upsert_v3_liquidity_positions(v3_pool_id, &v3_ticks)
            .unwrap();
        db.set_v3_liquidity_update_marker(v3_pool_id, SNAPSHOT_BLOCK, 0)
            .unwrap();

        let v4_exchange = db
            .upsert_exchange(CHAIN, "uniswap_v4", factory, None)
            .unwrap();
        let manager = Address::repeat_byte(0x44);
        db.upsert_pool_manager(manager, CHAIN, "uniswap_v4", None, v4_exchange.id)
            .unwrap();
        let v4_hash = format!("0x{}", alloy::primitives::B256::from([0xAB; 32]));
        db.upsert_v4_pools(
            CHAIN,
            &manager.to_checksum(None),
            1_000_000,
            &[V4PoolRowInput {
                pool_hash: v4_hash.clone(),
                hooks: Address::ZERO,
                currency0_address: Address::repeat_byte(0x22),
                currency1_address: Address::repeat_byte(0x33),
                fee: 0,
                tick_spacing: 60,
            }],
        )
        .unwrap();
        let v4_pool_id = {
            let conn = db.lock();
            DegenbotDb::fetch_v4_pool_update_state_on_conn(&conn, &v4_hash, CHAIN)
                .unwrap()
                .unwrap()
                .pool_id
        };
        let mut v4_ticks: HashMap<i32, LiquidityAtTick> = HashMap::new();
        v4_ticks.insert(120, tick(5, 5));
        db.upsert_v4_liquidity_positions(v4_pool_id, &v4_ticks)
            .unwrap();
        db.set_v4_liquidity_update_marker(v4_pool_id, SNAPSHOT_BLOCK, 0)
            .unwrap();

        Seeded {
            v3_key,
            v3_pool_id,
            v4_hash,
            v4_pool_id,
        }
    }

    /// The diagnostic handle answers one pool's committed state AND its full
    /// map: the map is read at the state's own snapshot block, and the identity
    /// and tick spacing come from that same committed state.
    #[test]
    fn a_read_only_handle_answers_a_v3_verification_state_and_its_full_map() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("verify-v3.db");
        let seeded = seed_verification_database(&path);
        let (handle, _state) = PoolUpdaterDb::open_read_only(&path).unwrap();

        let view = handle
            .verification(|tx| tx.v3_verification_state(CHAIN, &seeded.v3_key))
            .unwrap()
            .expect("the seeded V3 pool is committed");

        assert_eq!(view.state.pool_id, seeded.v3_pool_id);
        assert_eq!(view.state.tick_spacing, 10);
        assert_eq!(view.state.snapshot_block(), SNAPSHOT_BLOCK);
        let mut ticks: Vec<i32> = view.liquidity.keys().copied().collect();
        ticks.sort_unstable();
        assert_eq!(ticks, vec![-10, 10], "the full map, not a touched subset");
        assert!(
            view.liquidity
                .values()
                .all(|at_tick| at_tick.block == SNAPSHOT_BLOCK),
            "every reconstituted row carries the state's snapshot block"
        );

        let computed = view.into_update();
        assert_eq!(computed.pool_id, seeded.v3_pool_id);
        assert_eq!(computed.tick_spacing, 10);
        assert_eq!(computed.tick_data.len(), 2);
        assert!(
            computed.last_event.is_none(),
            "a diagnostic read names no applied event"
        );
    }

    /// The V4 twin: one door pairs the managed pool's state with its full map.
    #[test]
    fn a_read_only_handle_answers_a_v4_verification_state_and_its_full_map() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("verify-v4.db");
        let seeded = seed_verification_database(&path);
        let (handle, _state) = PoolUpdaterDb::open_read_only(&path).unwrap();

        let view = handle
            .verification(|tx| tx.v4_verification_state(&seeded.v4_hash, CHAIN))
            .unwrap()
            .expect("the seeded V4 pool is committed");

        assert_eq!(view.state.pool_id, seeded.v4_pool_id);
        assert_eq!(view.state.tick_spacing, 60);
        assert_eq!(view.state.snapshot_block(), SNAPSHOT_BLOCK);
        assert_eq!(view.liquidity[&120].block, SNAPSHOT_BLOCK);
        assert_eq!(view.into_update().tick_data.len(), 1);
    }

    /// A key that names no committed pool answers `None` inside the one
    /// transaction instead of fabricating a state.
    #[test]
    fn a_read_only_handle_answers_none_for_a_pool_the_chain_does_not_hold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.db");
        let seeded = seed_verification_database(&path);
        let (handle, _state) = PoolUpdaterDb::open_read_only(&path).unwrap();

        assert!(handle
            .verification(
                |tx| tx.v3_verification_state(CHAIN, "0x0000000000000000000000000000000000000001")
            )
            .unwrap()
            .is_none());
        assert!(handle
            .verification(|tx| tx.v4_verification_state("0x00", CHAIN))
            .unwrap()
            .is_none());
        assert!(
            handle
                .verification(|tx| tx.v3_verification_state(CHAIN + 1, &seeded.v3_key))
                .unwrap()
                .is_none(),
            "a pool is unique only within its own chain"
        );
    }

    /// A body's refusal reaches its caller unchanged and releases the
    /// transaction, so the same handle reads again afterwards.
    #[test]
    fn a_refused_verification_body_releases_the_transaction_with_its_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refused.db");
        let seeded = seed_verification_database(&path);
        let (handle, _state) = PoolUpdaterDb::open_read_only(&path).unwrap();

        let refused: Result<(), DbError> =
            handle.verification(|_tx| Err(DbError::Decode("the body refused the load".into())));
        assert!(
            matches!(refused, Err(DbError::Decode(message)) if message.contains("refused")),
            "a body's refusal is its own error"
        );
        assert!(
            handle
                .verification(|tx| tx.v3_verification_state(CHAIN, &seeded.v3_key))
                .unwrap()
                .is_some(),
            "the refused body left no transaction or lock behind"
        );
    }

    /// The resume snapshot is the operator-facing cursor read: only this
    /// chain's ACTIVE rows, ordered by name, with a never-updated exchange
    /// keeping its `None` cursor.
    #[test]
    fn exchange_resume_cursors_answer_the_chains_active_rows_ordered_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resume.db");
        let (db, _state) = crate::fixture::FixtureDb::open_for_writes(&path).unwrap();
        let factory = Address::repeat_byte(0xf1);
        let uniswap_v3 = db
            .upsert_exchange(CHAIN, "uniswap_v3", factory, None)
            .unwrap();
        let sushiswap_v2 = db
            .upsert_exchange(CHAIN, "sushiswap_v2", factory, None)
            .unwrap();
        let inactive = db
            .upsert_exchange(CHAIN, "pancakeswap_v3", factory, None)
            .unwrap();
        let foreign = db
            .upsert_exchange(CHAIN + 1, "uniswap_v4", factory, None)
            .unwrap();
        for exchange in [&uniswap_v3, &sushiswap_v2, &foreign] {
            db.set_exchange_active(exchange.id, true).unwrap();
        }
        assert!(!inactive.active);
        db.set_exchange_last_update_block(CHAIN, uniswap_v3.id, 1_000)
            .unwrap();
        db.set_exchange_last_update_block(CHAIN + 1, foreign.id, 7)
            .unwrap();
        drop(db);

        let (handle, _state) = PoolUpdaterDb::open_read_only(&path).unwrap();
        let cursors = handle.exchange_resume_cursors(CHAIN).unwrap();

        assert_eq!(
            cursors
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            vec!["sushiswap_v2", "uniswap_v3"],
            "only the chain's active rows, ordered by name"
        );
        assert_eq!(
            cursors[0].last_update_block, None,
            "a never-updated exchange keeps its None cursor"
        );
        assert_eq!(cursors[1].last_update_block, Some(1_000));
        assert_eq!(handle.exchange_resume_cursors(CHAIN + 2).unwrap(), []);
    }
}
