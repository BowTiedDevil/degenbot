//! The pool updater's write handle: [`PoolUpdaterDb`].
//!
//! One handle owns the ONE write connection a pool run writes through,
//! and exposes nothing else. Its production constructor (`open`) opens the file
//! for writes; its fixture constructor (`borrow_fixture`, the `sql-ledger` lane)
//! borrows the write-capable handle a capture suite armed with the statement
//! ledger (`LedgerDb::db`), so a replayed cassette records exactly the
//! statements the run itself issues.
//!
//! The write capability is borrowed by the coordinator's chunk transaction, which
//! takes the connection's lock only inside its own synchronous windows. A caller
//! therefore never spells a lock, a connection, or a transaction to drive a pool
//! chunk.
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

use alloy::primitives::{Address, B256};
use hashbrown::HashMap;
use parking_lot::MutexGuard;
use rusqlite::Connection;

use degenbot_math::concentrated_liquidity::liquidity_mapping::LiquidityAtTick;

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::migrate::SchemaState;
use crate::read::ExchangeResumeState;
use crate::rows::decode::decode_address;
use crate::rows::{ExchangeRow, LiquidityPoolRow};
use crate::sync::error::SyncError;
use crate::sync::fence::PreviewGuard;
use crate::sync::identity::ProjectionId;
use crate::sync::pool_continuous::PoolSubject;
use crate::sync::pool_sync::{
    BlockCoordinate, EventPosition, PoolSyncCursor, PoolSyncError, PoolSyncReport, ReceiptVerdict,
    ScanFrontier, ScanFrontierAdvance,
};
use crate::sync::pool_sync_tx::PoolSyncTransaction;
use crate::sync::registry::{DiagnosticWrite, RunRecord, RunRegistry};
use crate::verification::{self, VerificationPass, VerificationPassKind};
use crate::{BlockLog, ComputedLiquidityUpdate, LiquidityDelta, PoolUpdateState};

/// Where the handle's connection comes from.
enum PoolUpdaterConnection<'db> {
    /// A connection this handle opened and owns.
    Owned(DegenbotDb),
    /// A borrowed write handle, used by fixture ledgers and by production
    /// per-manager verification views.
    Fixture(&'db DegenbotDb),
}

/// The complete immutable V4 identity and liquidity stamp used by bootstrap resume.
#[derive(Debug, Clone)]
pub struct V4PoolBootstrapState {
    /// The manager that owns this managed-pool row.
    pub manager: Address,
    /// The stored pool id, currencies, fee, spacing, and hooks.
    pub key: crate::discovery::V4PoolRowInput,
    /// The managed-pool id and the map's committed stamp.
    pub state: PoolUpdateState,
}

/// A run's write handle, or a diagnostic's read-only handle.
///
/// See this module's documentation for the three constructors and the doors
/// that do not exist.
pub struct PoolUpdaterDb<'db> {
    connection: PoolUpdaterConnection<'db>,
    database: Option<PathBuf>,
    verification_scope: Option<VerificationScope>,
}

#[derive(Clone, Copy, Debug)]
struct VerificationScope {
    manager: Address,
    include_v3: bool,
}

impl std::fmt::Debug for PoolUpdaterDb<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PoolUpdaterDb")
            .field("database", &self.database)
            .finish_non_exhaustive()
    }
}

/// The columns and joins every V4 bootstrap read shares; the caller appends the
/// predicate its own read is scoped by.
const V4_BOOTSTRAP_ROWS: &str = "SELECT manager.address, managed.id, v4.pool_hash, v4.hooks, \
            currency0.address, currency1.address, v4.fee_currency0, \
            v4.fee_currency1, v4.tick_spacing, v4.liquidity_update_block, \
            v4.liquidity_update_log_index \
     FROM uniswap_v4_pools v4 \
     JOIN managed_pools managed ON managed.id = v4.managed_pool_id \
     JOIN pool_managers manager ON manager.id = managed.manager_id \
     JOIN erc20_tokens currency0 ON currency0.id = v4.currency0_id \
     JOIN erc20_tokens currency1 ON currency1.id = v4.currency1_id";

type V4BootstrapRow = (
    String,
    i64,
    String,
    String,
    String,
    String,
    i64,
    i64,
    i32,
    Option<i64>,
    Option<i64>,
);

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
                verification_scope: None,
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
                verification_scope: None,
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
            verification_scope: None,
        }
    }

    /// A verification-only view over the same connection. V4 pool lists, state
    /// reads, and computes name exactly `manager`; `include_v3` lets a per-manager
    /// verification loop run the V3 pass only once. Ordinary handles are unscoped.
    #[must_use]
    pub fn for_v4_manager_verification(
        &self,
        manager: Address,
        include_v3: bool,
    ) -> PoolUpdaterDb<'_> {
        PoolUpdaterDb {
            connection: PoolUpdaterConnection::Fixture(self.connection.db()),
            database: self.database.clone(),
            verification_scope: Some(VerificationScope {
                manager,
                include_v3,
            }),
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

    /// Every chain id with at least one active exchange, ascending.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure.
    pub fn active_exchange_chain_ids(&self) -> Result<Vec<i64>, DbError> {
        self.db().fetch_active_exchange_chain_ids()
    }

    /// Record that `exchange_id`'s discovery scan began at genesis, so a later
    /// process — or this one after a restart — answers ADR-120's coverage
    /// question without re-running the scan.
    ///
    /// The record is durable and historical: it is written when a scan starts at
    /// block 0, and a pool exchange reset retires it alongside the rows the
    /// purge removes. A windowed scan records nothing, because nothing about the
    /// creation history was covered.
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] when no row of `chain_id` carries `exchange_id`:
    /// a record that reached no row would leave the coverage predicate false
    /// forever with nothing in the database naming what broke.
    pub fn mark_exchange_discovered_from_genesis(
        &self,
        chain_id: i64,
        exchange_id: i64,
    ) -> Result<(), DbError> {
        let conn = self.db().lock();
        crate::discovery_coverage::mark_covered_on_conn(&conn, chain_id, exchange_id)
    }

    /// The chain `exchange_id` belongs to, read through this handle.
    ///
    /// The chain comes from the data, never from operator input: `exchanges.id` is the
    /// table's PRIMARY KEY, so a row id determines its chain uniquely, and a fence built
    /// from a typed chain could hold a valid guard on the wrong projection.
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] when no row carries `exchange_id` — an absent exchange
    /// is a typed refusal, never a silent default.
    pub fn exchange_chain_id(&self, exchange_id: i64) -> Result<i64, DbError> {
        let conn = self.db().lock();
        conn.query_row(
            "SELECT chain_id FROM exchanges WHERE id = ?1",
            [exchange_id],
            |row| row.get(0),
        )
        .map_err(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => {
                DbError::MissingRow(format!("exchanges row for exchange {exchange_id}"))
            }
            other => DbError::Sqlite(other),
        })
    }

    /// Whether `exchange_id`'s discovery has ever begun at genesis: the durable
    /// half of the ADR-120 coverage predicate, read through this handle.
    ///
    /// A row that never recorded the fact reads `false` — absence claims nothing
    /// — while a row that is not there at all is refused, so a run's completion
    /// decision names a missing exchange instead of reporting it as uncovered.
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] when no row of `chain_id` carries `exchange_id`.
    pub fn exchange_discovered_from_genesis(
        &self,
        chain_id: i64,
        exchange_id: i64,
    ) -> Result<bool, DbError> {
        let conn = self.db().lock();
        crate::discovery_coverage::covers_genesis_on_conn(&conn, chain_id, exchange_id)
    }

    /// The durable legacy adoption/resolution state for `exchange_id` on
    /// `chain_id` (schema v25 baseline, staged evidence, resolution).
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] for an absent or wrong-chain exchange, or a
    /// decode failure for a malformed stored baseline.
    pub fn exchange_legacy_adoption_state(
        &self,
        chain_id: i64,
        exchange_id: i64,
    ) -> Result<crate::discovery_coverage::LegacyAdoptionState, DbError> {
        let conn = self.db().lock();
        crate::discovery_coverage::legacy_adoption_state_on_conn(&conn, chain_id, exchange_id)
    }

    /// The durable discovery/event scan frontier for `exchange_id`, or `None`
    /// when no verified scan has recorded one yet. Distinct from per-pool
    /// liquidity cursors: this is never a completeness stamp.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError::Db`] for a missing exchange, a decode failure, or
    /// the underlying SQLite failure.
    pub fn exchange_scan_frontier(
        &self,
        exchange_id: i64,
    ) -> Result<Option<ScanFrontier>, PoolSyncError> {
        let connection = self.lock();
        crate::sync::pool_sync::scan_frontier_on(&connection, exchange_id)
    }

    /// Advance (or explicitly rewind) the durable scan frontier for
    /// `exchange_id` in one transaction. Callers pass only a coordinate they
    /// already verified canonical.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for a refused non-monotonic advance, conflict,
    /// missing exchange, or the underlying SQLite failure.
    pub fn advance_exchange_scan_frontier(
        &self,
        exchange_id: i64,
        advance: &ScanFrontierAdvance,
    ) -> Result<ScanFrontier, PoolSyncError> {
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        let frontier = crate::sync::pool_sync::apply_scan_frontier_advance_on(
            &transaction,
            exchange_id,
            advance,
        )?;
        transaction.commit()?;
        Ok(frontier)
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

    /// Whether a V2/V3 pool's family detail row exists, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_family_detail_exists_on_conn`].
    pub fn family_detail_exists(&self, pool_id: i64, kind: &str) -> Result<bool, DbError> {
        let conn = self.connection.lock();
        DegenbotDb::fetch_family_detail_exists_on_conn(&conn, pool_id, kind)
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
        if self
            .verification_scope
            .is_some_and(|scope| !scope.include_v3)
        {
            return Ok(Vec::new());
        }
        let conn = self.connection.lock();
        DegenbotDb::fetch_v3_pool_addresses_on_conn(&conn, chain_id)
    }

    /// Every committed V3 `(pools.id, address)` row for one exchange on
    /// `chain_id`, in id order, read through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_v3_pool_identities_for_exchange_on_conn`].
    pub fn v3_pool_identities_for_exchange(
        &self,
        chain_id: i64,
        exchange_id: i64,
        kind: &str,
    ) -> Result<Vec<(i64, Address)>, DbError> {
        if self
            .verification_scope
            .is_some_and(|scope| !scope.include_v3)
        {
            return Ok(Vec::new());
        }
        let conn = self.connection.lock();
        DegenbotDb::fetch_v3_pool_identities_for_exchange_on_conn(
            &conn,
            chain_id,
            exchange_id,
            kind,
        )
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
        if self
            .verification_scope
            .is_some_and(|scope| !scope.include_v3)
        {
            return Ok(None);
        }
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
        let pools = DegenbotDb::fetch_v4_pool_hashes_on_conn(&conn, chain_id)?;
        if let Some(scope) = self.verification_scope {
            return Ok(pools
                .into_iter()
                .filter(|(_, manager)| *manager == scope.manager)
                .collect());
        }
        Ok(pools)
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
        if let Some(scope) = self.verification_scope {
            return DegenbotDb::fetch_v4_pool_update_state_for_manager_on_conn(
                &conn,
                pool_hash,
                pool_manager_chain,
                scope.manager,
            );
        }
        DegenbotDb::fetch_v4_pool_update_state_on_conn(&conn, pool_hash, pool_manager_chain)
    }

    /// The `PoolManager` configured for one exchange, or `None` when no manager names it.
    /// Multiple managers for one exchange are ambiguous and refused.
    #[expect(clippy::missing_errors_doc)]
    pub fn pool_manager_for_exchange(
        &self,
        chain_id: i64,
        exchange_id: i64,
    ) -> Result<Option<Address>, DbError> {
        let conn = self.connection.lock();
        let mut stmt = conn
            .prepare("SELECT address FROM pool_managers WHERE chain = ?1 AND exchange_id = ?2")?;
        let rows = stmt
            .query_map(rusqlite::params![chain_id, exchange_id], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if rows.len() > 1 {
            return Err(DbError::Decode(format!(
                "exchange {exchange_id} has {} configured PoolManagers",
                rows.len()
            )));
        }
        rows.first()
            .map(|address| decode_address(address))
            .transpose()
    }

    /// Load every committed V4 row once, keyed by `(PoolManager, PoolId)`.
    /// Bootstrap uses this map instead of issuing one query per discovered pool.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when a row cannot be read, or [`DbError::Decode`] when
    /// an exact duplicate, address, fee, hash, or stamp is malformed.
    pub fn v4_pool_bootstrap_states(
        &self,
        chain_id: i64,
    ) -> Result<HashMap<(Address, B256), V4PoolBootstrapState>, DbError> {
        let conn = self.connection.lock();
        let rows = Self::read_v4_bootstrap_rows(
            &conn,
            &format!("{V4_BOOTSTRAP_ROWS} WHERE manager.chain = ?1"),
            [chain_id],
        )?;
        Self::decode_v4_bootstrap_states(rows, chain_id)
    }

    /// Load the committed V4 rows of ONE manager once, keyed by
    /// `(PoolManager, PoolId)`. Coordinator runs scope their census to the
    /// exchange's configured manager, so they never decode another manager's
    /// rows on the chain.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when a row cannot be read, or [`DbError::Decode`] when
    /// an exact duplicate, address, fee, hash, or stamp is malformed.
    pub fn v4_pool_bootstrap_states_for_manager(
        &self,
        chain_id: i64,
        manager: Address,
    ) -> Result<HashMap<(Address, B256), V4PoolBootstrapState>, DbError> {
        let conn = self.connection.lock();
        let rows = Self::read_v4_bootstrap_rows(
            &conn,
            &format!("{V4_BOOTSTRAP_ROWS} WHERE manager.chain = ?1 AND manager.address = ?2"),
            rusqlite::params![chain_id, manager.to_checksum(None)],
        )?;
        Self::decode_v4_bootstrap_states(rows, chain_id)
    }

    /// Read ONE V4 row by chain, `PoolManager`, and pool id, including its complete
    /// immutable key.
    ///
    /// The statement names the manager and the stored hash, so a per-pool gate
    /// reads the one row it judges and never decodes the chain's other V4 rows:
    /// an unrelated malformed row costs that row's own read, not this one. The
    /// row decodes through the same body the whole-chain prefetch uses, so its
    /// identity, fee pair, tick spacing, and stamp are judged identically, and
    /// an exact duplicate at one manager is refused rather than silently picked.
    ///
    /// A hash stored in another case is reached by one folded retry AFTER the
    /// exact match misses, so a row written before the canonical
    /// `B256::to_string` spelling existed still answers here and its identity
    /// comparison stays the caller's to refuse, instead of reading as a pool that
    /// was never committed.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the row cannot be read, or [`DbError::Decode`] when
    /// the asked-for pool id is not a `B256` or the row's exact duplicate, address,
    /// fee, or stamp is malformed.
    pub fn v4_pool_bootstrap_state(
        &self,
        chain_id: i64,
        manager: Address,
        pool_hash: &str,
    ) -> Result<Option<V4PoolBootstrapState>, DbError> {
        pool_hash.parse::<B256>().map_err(|error| {
            DbError::Decode(format!("invalid V4 pool hash {pool_hash}: {error}"))
        })?;
        let conn = self.connection.lock();
        let manager_address = manager.to_checksum(None);
        let mut rows = Self::read_v4_bootstrap_rows(
            &conn,
            &format!(
                "{V4_BOOTSTRAP_ROWS} WHERE manager.chain = ?1 \
                 AND manager.address = ?2 AND v4.pool_hash = ?3"
            ),
            rusqlite::params![chain_id, manager_address, pool_hash],
        )?;
        if rows.is_empty() {
            rows = Self::read_v4_bootstrap_rows(
                &conn,
                &format!(
                    "{V4_BOOTSTRAP_ROWS} WHERE manager.chain = ?1 \
                     AND manager.address = ?2 AND v4.pool_hash COLLATE NOCASE = ?3"
                ),
                rusqlite::params![chain_id, manager_address, pool_hash],
            )?;
        }
        if rows.len() > 1 {
            return Err(DbError::Decode(format!(
                "V4 pool {pool_hash} at PoolManager {manager} has {} duplicate rows on chain {chain_id}",
                rows.len()
            )));
        }
        rows.pop().map(Self::decode_v4_bootstrap_row).transpose()
    }

    /// Read ONE committed V4 row by chain, `PoolManager`, and managed-pool id.
    /// This is the indexed single-row lookup used for newly committed pools and
    /// per-pool marker refreshes; it never scans the chain's other V4 rows.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the row cannot be read, or [`DbError::Decode`]
    /// when the row's exact duplicate, address, fee, hash, or stamp is malformed.
    pub fn v4_pool_bootstrap_state_for_managed_pool(
        &self,
        chain_id: i64,
        manager: Address,
        managed_pool_id: i64,
    ) -> Result<Option<V4PoolBootstrapState>, DbError> {
        let conn = self.connection.lock();
        let mut rows = Self::read_v4_bootstrap_rows(
            &conn,
            &format!(
                "{V4_BOOTSTRAP_ROWS} WHERE manager.chain = ?1 AND manager.address = ?2 \
                 AND managed.id = ?3"
            ),
            rusqlite::params![chain_id, manager.to_checksum(None), managed_pool_id],
        )?;
        if rows.len() > 1 {
            return Err(DbError::Decode(format!(
                "managed V4 pool {managed_pool_id} at PoolManager {manager} has {} duplicate rows on chain {chain_id}",
                rows.len()
            )));
        }
        rows.pop().map(Self::decode_v4_bootstrap_row).transpose()
    }

    fn decode_v4_bootstrap_states(
        rows: Vec<V4BootstrapRow>,
        chain_id: i64,
    ) -> Result<HashMap<(Address, B256), V4PoolBootstrapState>, DbError> {
        let mut states = HashMap::with_capacity(rows.len());
        for row in rows {
            let state = Self::decode_v4_bootstrap_row(row)?;
            let manager = state.manager;
            let pool_hash = state.key.pool_hash.clone();
            let pool_id = pool_hash.parse::<B256>().map_err(|error| {
                DbError::Decode(format!("invalid V4 pool hash {pool_hash}: {error}"))
            })?;
            if states.insert((manager, pool_id), state).is_some() {
                return Err(DbError::Decode(format!(
                    "V4 pool {pool_hash} at PoolManager {manager} has duplicate rows on chain {chain_id}"
                )));
            }
        }
        Ok(states)
    }

    fn read_v4_bootstrap_rows(
        conn: &rusqlite::Connection,
        statement: &str,
        params: impl rusqlite::Params,
    ) -> Result<Vec<V4BootstrapRow>, DbError> {
        let mut stmt = conn.prepare(statement)?;
        let rows = stmt
            .query_map(params, |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i32>(8)?,
                    row.get::<_, Option<i64>>(9)?,
                    row.get::<_, Option<i64>>(10)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn decode_v4_bootstrap_row(row: V4BootstrapRow) -> Result<V4PoolBootstrapState, DbError> {
        let (
            manager,
            pool_id,
            pool_hash,
            hooks,
            currency0,
            currency1,
            fee0,
            fee1,
            tick_spacing,
            block,
            log_index,
        ) = row;
        if fee0 != fee1 {
            return Err(DbError::Decode(format!(
                "V4 pool {pool_hash} has asymmetric fees {fee0}/{fee1}"
            )));
        }
        let last_update = match (block, log_index) {
            (Some(block), Some(log_index)) => Some(BlockLog {
                block: u64::try_from(block).map_err(|_| {
                    DbError::Decode(format!("V4 pool {pool_hash} has negative block {block}"))
                })?,
                log_index: u64::try_from(log_index).map_err(|_| {
                    DbError::Decode(format!(
                        "V4 pool {pool_hash} has negative log index {log_index}"
                    ))
                })?,
            }),
            (None, None) => None,
            (block, log_index) => {
                return Err(DbError::Decode(format!(
                    "V4 pool {pool_hash} has partial liquidity stamp {block:?}/{log_index:?}"
                )));
            }
        };
        Ok(V4PoolBootstrapState {
            manager: decode_address(&manager)?,
            key: crate::discovery::V4PoolRowInput {
                pool_hash,
                hooks: decode_address(&hooks)?,
                currency0_address: decode_address(&currency0)?,
                currency1_address: decode_address(&currency1)?,
                fee: fee0,
                tick_spacing: i64::from(tick_spacing),
            },
            state: PoolUpdateState {
                pool_id,
                tick_spacing,
                last_update,
            },
        })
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
        if let Some(scope) = self.verification_scope {
            return DegenbotDb::compute_v4_liquidity_update_for_manager_on_conn(
                &conn,
                pool_hash,
                pool_manager_chain,
                scope.manager,
                events,
            );
        }
        DegenbotDb::compute_v4_liquidity_update_on_conn(
            &conn,
            pool_hash,
            pool_manager_chain,
            events,
        )
    }

    /// The V4 delta at one explicit `PoolManager`, computed through this handle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::compute_v4_liquidity_update_for_manager_on_conn`].
    pub fn v4_liquidity_update_for_manager(
        &self,
        pool_hash: &str,
        pool_manager_chain: i64,
        manager: Address,
        events: &[LiquidityDelta],
    ) -> Result<Option<ComputedLiquidityUpdate>, DbError> {
        let conn = self.connection.lock();
        DegenbotDb::compute_v4_liquidity_update_for_manager_on_conn(
            &conn,
            pool_hash,
            pool_manager_chain,
            manager,
            events,
        )
    }

    /// The chain's active exchanges' derived resume states, read through this
    /// handle in ONE read transaction.
    ///
    /// This is the operator-facing snapshot a failed run leaves: per active
    /// exchange on `chain_id` (ordered by name), the derived subject-union
    /// counts (including cursor-less registered subjects), the sticky coverage
    /// floor matching `exchange_sync_status`, and the ready-subject maximum;
    /// legacy exchange-marker metadata is not consulted.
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

    /// Register pools as `Pending` for one exchange in the managed-pool
    /// sync store (ADR-119): idempotent, one transaction, every subject
    /// validated against its family's table before any row is written.
    /// Returns how many rows were newly inserted.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for an unknown or wrong-exchange subject, or the
    /// underlying SQLite failure.
    pub fn register_pool_sync_subjects(
        &self,
        exchange_id: i64,
        subjects: &[PoolSubject],
    ) -> Result<u64, PoolSyncError> {
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        let inserted = crate::sync::pool_sync::register_on(&transaction, exchange_id, subjects)?;
        transaction.commit()?;
        Ok(inserted)
    }

    /// Read one pool's sync cursor through this handle, or `None` when no
    /// row registers it.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] when the stored row does not decode, or the
    /// underlying SQLite failure.
    pub fn pool_sync_cursor(
        &self,
        subject: PoolSubject,
    ) -> Result<Option<PoolSyncCursor>, PoolSyncError> {
        let connection = self.lock();
        crate::sync::pool_sync::cursor_on(&connection, subject)
    }

    /// The derived sync report for one exchange (ADR-119 D8), read from
    /// the per-pool rows on every call.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] when a stored row does not decode, or the
    /// underlying SQLite failure.
    pub fn pool_sync_report(&self, exchange_id: i64) -> Result<PoolSyncReport, PoolSyncError> {
        let connection = self.lock();
        crate::sync::pool_sync::report_on(&connection, exchange_id)
    }

    /// Every stored sync cursor for one exchange, ordered by
    /// `(subject_kind, subject_id)`.
    ///
    /// This is the durable enumeration a restart needs: a dynamically
    /// discovered pool is recovered from its own row rather than from a
    /// caller's remembered subject list.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] when a stored row does not decode, or the
    /// underlying SQLite failure.
    pub fn pool_sync_cursors(
        &self,
        exchange_id: i64,
    ) -> Result<Vec<PoolSyncCursor>, PoolSyncError> {
        let connection = self.lock();
        crate::sync::pool_sync::all_cursors_on(&connection, exchange_id)
    }

    /// Read the cursors of the named subjects that are registered for
    /// `exchange_id` in one exchange-scoped scan (ADR-119). Subjects with no
    /// registered row are omitted; the result is ordered as stored.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] when a stored row does not decode, or the
    /// underlying SQLite failure.
    pub fn pool_sync_cursors_among(
        &self,
        exchange_id: i64,
        subjects: &[PoolSubject],
    ) -> Result<Vec<PoolSyncCursor>, PoolSyncError> {
        let connection = self.lock();
        crate::sync::pool_sync::cursors_among_on(&connection, exchange_id, subjects)
    }

    /// Every live (`catching_up` / `ready`) cursor for one exchange, scoped by
    /// the state index rather than loading all cursor rows on every step.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] when a stored row does not decode, or the underlying
    /// `SQLite` failure.
    pub fn pool_sync_live_cursors(
        &self,
        exchange_id: i64,
    ) -> Result<Vec<PoolSyncCursor>, PoolSyncError> {
        let connection = self.lock();
        crate::sync::pool_sync::live_cursors_on(&connection, exchange_id)
    }

    /// Subjects left in `Snapshotting` for one exchange by a crashed
    /// predecessor, read from the state index.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] when a stored row does not decode, or the underlying
    /// `SQLite` failure.
    pub fn pool_sync_stale_snapshotting(
        &self,
        exchange_id: i64,
    ) -> Result<Vec<PoolSubject>, PoolSyncError> {
        let connection = self.lock();
        crate::sync::pool_sync::stale_snapshotting_on(&connection, exchange_id)
    }

    /// Whether one subject already has a durable sync cursor on this exchange.
    /// Discovery identity checks use this indexed point read instead of
    /// materializing every registered subject at startup.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] on the underlying `SQLite` failure.
    pub fn pool_sync_has_cursor(
        &self,
        exchange_id: i64,
        subject: PoolSubject,
    ) -> Result<bool, PoolSyncError> {
        let connection = self.lock();
        crate::sync::pool_sync::cursor_exists_on(&connection, exchange_id, subject)
    }

    /// Every durable receipt position for one exchange, ordered by subject
    /// and position. Used by the coordinator's scan-level receipt cache.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] when a stored row does not decode, or the
    /// underlying SQLite failure.
    pub fn pool_sync_receipt_positions(
        &self,
        exchange_id: i64,
    ) -> Result<Vec<(PoolSubject, u64, u64)>, PoolSyncError> {
        let connection = self.lock();
        crate::sync::pool_sync::all_receipt_positions_on(&connection, exchange_id)
    }

    /// The family rows owned by `exchange_id` as sorted id lists: `pools.id`
    /// and `managed_pools.id`. Used by the coordinator's receipt-subject cache.
    ///
    /// # Errors
    ///
    /// The underlying SQLite failure.
    pub fn pool_sync_exchange_subject_ids(
        &self,
        exchange_id: i64,
    ) -> Result<(Vec<i64>, Vec<i64>), PoolSyncError> {
        let connection = self.lock();
        crate::sync::pool_sync::exchange_subject_ids_on(&connection, exchange_id)
    }

    /// Every registered subject for one exchange, in the same stable order.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] when a stored row does not decode, or the
    /// underlying SQLite failure.
    pub fn pool_sync_subjects(&self, exchange_id: i64) -> Result<Vec<PoolSubject>, PoolSyncError> {
        self.pool_sync_cursors(exchange_id)
            .map(|cursors| cursors.into_iter().map(|cursor| cursor.subject()).collect())
    }

    /// Record durable receipts for events already applied to one pool
    /// (ADR-119 D4 idempotency evidence): idempotent, one transaction, and
    /// bounded because a snapshot commit drops every receipt at or below its
    /// pin. Returns how many positions were newly recorded.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for an unknown or unregistered subject, or the
    /// underlying SQLite failure.
    pub fn record_pool_sync_receipts(
        &self,
        exchange_id: i64,
        subject: PoolSubject,
        positions: &[EventPosition],
    ) -> Result<u64, PoolSyncError> {
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        let recorded = crate::sync::pool_sync::record_receipts_on(
            &transaction,
            exchange_id,
            subject,
            positions,
        )?;
        transaction.commit()?;
        Ok(recorded)
    }

    /// The receipted positions at or before `through` for one pool.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] when a stored position does not decode, or the
    /// underlying SQLite failure.
    pub fn pool_sync_receipts(
        &self,
        exchange_id: i64,
        subject: PoolSubject,
        through: BlockCoordinate,
    ) -> Result<Vec<EventPosition>, PoolSyncError> {
        let connection = self.lock();
        crate::sync::pool_sync::receipts_on(&connection, exchange_id, subject, through)
    }

    /// Classify `position` against one pool's durable receipts, given the
    /// `synced_through` coordinate its cursor reports (ADR-119 D4, bounded to
    /// [`crate::sync::pool_sync::RECEIPT_RETENTION_BLOCKS`]).
    ///
    /// [`ReceiptVerdict::Present`] is a duplicate, [`ReceiptVerdict::Absent`] a
    /// genuine late arrival, and [`ReceiptVerdict::Pruned`] evidence that aged
    /// out — never silently folded into either of the other two.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for an unknown subject or the underlying failure.
    pub fn pool_sync_receipt_verdict(
        &self,
        exchange_id: i64,
        subject: PoolSubject,
        position: EventPosition,
        synced_through: BlockCoordinate,
    ) -> Result<ReceiptVerdict, PoolSyncError> {
        let connection = self.lock();
        crate::sync::pool_sync::receipt_verdict_on(
            &connection,
            exchange_id,
            subject,
            position,
            synced_through,
        )
    }

    /// Run `work` inside ONE transaction scoped to one exchange's pool sync
    /// state, committing only when it returns `Ok` (ADR-119 D2/D9).
    ///
    /// The closure receives a [`PoolSyncTransaction`], whose
    /// [`PoolSyncTransaction::connection`] is this same transaction: a
    /// family's own snapshot or event writes issued through it and the cursor
    /// writes issued beside them share one commit point, so a failed batch
    /// leaves neither visible.
    ///
    /// # Errors
    ///
    /// Whatever `work` returns; a `PoolSyncError` or [`DbError`] converts into
    /// the caller's error type.
    pub fn pool_sync_transaction<T, E>(
        &self,
        exchange_id: i64,
        work: impl FnOnce(&PoolSyncTransaction<'_>) -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: From<PoolSyncError> + From<DbError>,
    {
        let mut connection = self.lock();
        let transaction = connection.transaction().map_err(DbError::from)?;
        let scoped = PoolSyncTransaction::new(&transaction, exchange_id);
        let outcome = work(&scoped)?;
        transaction.commit().map_err(DbError::from)?;
        Ok(outcome)
    }

    /// The next snapshot batch to read for one exchange: at most `limit`
    /// `Pending` / `ResnapshotRequired` subjects in stable order.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError::ZeroLimit`] for a zero limit, or the underlying
    /// SQLite failure.
    pub fn pending_pool_sync_batch(
        &self,
        exchange_id: i64,
        limit: usize,
    ) -> Result<Vec<PoolSubject>, PoolSyncError> {
        let connection = self.lock();
        crate::sync::pool_sync::pending_batch_on(&connection, exchange_id, limit)
    }

    /// Move a batch into `Snapshotting` (ADR-119 D1) in one transaction.
    /// Returns how many pools moved.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for the refused subject; the batch moves nothing.
    pub fn begin_pool_snapshot_batch(
        &self,
        exchange_id: i64,
        subjects: &[PoolSubject],
    ) -> Result<u64, PoolSyncError> {
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        let moved = crate::sync::pool_sync::begin_snapshot_on(&transaction, exchange_id, subjects)?;
        transaction.commit()?;
        Ok(moved)
    }

    /// Commit one snapshot batch at `pin` atomically (ADR-119 D2/D3):
    /// every subject's snapshot and synced-through coordinates become
    /// the pin. Returns how many pools newly committed; re-committing
    /// the identical batch at the identical pin returns `0`.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for the refused subject; nothing is committed.
    pub fn commit_pool_snapshot_batch(
        &self,
        exchange_id: i64,
        pin: BlockCoordinate,
        subjects: &[PoolSubject],
    ) -> Result<u64, PoolSyncError> {
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        let committed =
            crate::sync::pool_sync::commit_snapshot_on(&transaction, exchange_id, pin, subjects)?;
        transaction.commit()?;
        Ok(committed)
    }

    /// Advance synced-through coverage for a batch to `through` in one
    /// transaction — including pools no event touched (ADR-119 D3).
    /// Pools whose coverage reaches `target` become `Ready`; a batch whose
    /// stored coordinate already equals `through` still re-evaluates that
    /// judgment, so an idle head turns `CatchingUp` into `Ready`. Returns how
    /// many pools actually moved.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for the refused subject; nothing advances.
    pub fn advance_pool_coverage(
        &self,
        exchange_id: i64,
        subjects: &[PoolSubject],
        through: BlockCoordinate,
        target: BlockCoordinate,
    ) -> Result<u64, PoolSyncError> {
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        let advanced = crate::sync::pool_sync::advance_coverage_on(
            &transaction,
            exchange_id,
            subjects,
            through,
            target,
        )?;
        transaction.commit()?;
        Ok(advanced)
    }

    /// Mark pools `ResnapshotRequired` (ADR-119 D7/D9) in one
    /// transaction. Returns how many pools newly marked.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for the refused subject; nothing is marked.
    pub fn mark_pool_sync_resnapshot_required(
        &self,
        exchange_id: i64,
        subjects: &[PoolSubject],
    ) -> Result<u64, PoolSyncError> {
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        let marked =
            crate::sync::pool_sync::mark_resnapshot_on(&transaction, exchange_id, subjects)?;
        transaction.commit()?;
        Ok(marked)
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
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        let value = read(&PoolDiagnosticTx {
            transaction: &transaction,
            verification_scope: self.verification_scope,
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

    /// The connection this capability reads through, for this crate's own
    /// capabilities only (the legacy-migration store's streaming reader and its
    /// per-subject lookups take it here rather than a raw door).
    pub(crate) fn read_connection(&self) -> MutexGuard<'_, Connection> {
        self.connection.lock()
    }

    /// Run `work` inside ONE transaction, committing only on `Ok` — the
    /// legacy-migration store's write unit (card B8-SC1).
    ///
    /// Crate-private because the SCOPE belongs to `PoolSyncMigrationStore`, not to
    /// this function: the store carries the exchange binding and refuses a row that
    /// names another, its cursor write cannot be reached without the projection
    /// writer fence its caller holds, and its checkpoint write is telemetry that no
    /// resume reads. An exchange argument here would restate a scope this function
    /// cannot enforce.
    ///
    /// # Errors
    ///
    /// Whatever `work` returns, or the transaction's own failure.
    pub(crate) fn pool_sync_migration_transaction<T>(
        &self,
        work: impl FnOnce(&Connection) -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        let mut connection = self.connection.lock();
        let transaction = connection.transaction()?;
        let outcome = work(&transaction)?;
        transaction.commit()?;
        Ok(outcome)
    }

    /// The handle's write connection, for this crate's own capabilities only:
    /// [`crate::sync::PoolChunkApply`] and the coordinator transaction take it
    /// inside their synchronous windows, and nothing outside this crate can name
    /// it.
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
    verification_scope: Option<VerificationScope>,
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
        let Some(state) = (match self.verification_scope {
            Some(scope) => DegenbotDb::fetch_v4_pool_update_state_for_manager_on_conn(
                self.transaction,
                pool_hash,
                pool_manager_chain,
                scope.manager,
            ),
            None => DegenbotDb::fetch_v4_pool_update_state_on_conn(
                self.transaction,
                pool_hash,
                pool_manager_chain,
            ),
        })?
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
    fn exchange_scan_frontier_doors_round_trip_advance_and_explicitly_rewind() {
        use crate::sync::pool_sync::ScanFrontierOrigin;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("frontier.db");
        let (db, _state) = crate::fixture::FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v3", Address::repeat_byte(0xf1), None)
            .unwrap();
        let handle = PoolUpdaterDb::borrow_fixture(db.handle());
        assert_eq!(handle.exchange_scan_frontier(exchange.id).unwrap(), None);

        let at_100 = BlockCoordinate::new(100, B256::repeat_byte(0xAA));
        let at_120 = BlockCoordinate::new(120, B256::repeat_byte(0xBB));
        let at_110 = BlockCoordinate::new(110, B256::repeat_byte(0xCC));
        assert_eq!(
            handle
                .advance_exchange_scan_frontier(
                    exchange.id,
                    &ScanFrontierAdvance::advance(at_100, ScanFrontierOrigin::Windowed),
                )
                .unwrap(),
            ScanFrontier::new(at_100, ScanFrontierOrigin::Windowed)
        );
        assert_eq!(
            handle.exchange_scan_frontier(exchange.id).unwrap(),
            Some(ScanFrontier::new(at_100, ScanFrontierOrigin::Windowed))
        );
        handle
            .advance_exchange_scan_frontier(
                exchange.id,
                &ScanFrontierAdvance::advance(at_120, ScanFrontierOrigin::Genesis),
            )
            .unwrap();
        assert!(
            matches!(
                handle.advance_exchange_scan_frontier(
                    exchange.id,
                    &ScanFrontierAdvance::advance(at_110, ScanFrontierOrigin::Windowed)
                ),
                Err(PoolSyncError::ScanFrontierRegression { .. })
            ),
            "a monotonic advance refuses a lower coordinate"
        );
        assert_eq!(
            handle
                .advance_exchange_scan_frontier(
                    exchange.id,
                    &ScanFrontierAdvance::rewind(at_110, ScanFrontierOrigin::Windowed),
                )
                .unwrap(),
            ScanFrontier::new(at_110, ScanFrontierOrigin::Genesis),
            "an explicit rewind lands and keeps the genesis origin"
        );
        assert_eq!(
            handle.exchange_scan_frontier(exchange.id).unwrap(),
            Some(ScanFrontier::new(at_110, ScanFrontierOrigin::Genesis))
        );
    }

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
                "INSERT INTO exchanges (id, chain_id, name, active, factory) \
                 VALUES (?1, 1, 'uniswap_v2', 1, ?2)",
                rusqlite::params![1, format!("0x{:040x}", 1)],
            )
            .unwrap();
        let exchanges = handle.active_exchanges(1).unwrap();
        assert_eq!(exchanges.len(), 1);
        assert_eq!(exchanges[0].id, 1);

        // The accessor's SQL runs against the real table: a renamed or missing column
        // fails here rather than at a rollout's fence acquisition.
        assert_eq!(
            handle.exchange_chain_id(1).unwrap(),
            1,
            "the row's chain_id is what the accessor answers"
        );
        assert!(
            matches!(
                handle.exchange_chain_id(999).unwrap_err(),
                DbError::MissingRow(_)
            ),
            "an absent exchange is a typed refusal, never a silent default"
        );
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
                "INSERT INTO exchanges (id, chain_id, name, active, factory) \
                 VALUES (?1, 1, 'uniswap_v2', 1, ?2)",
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
        let v4_hash = alloy::primitives::B256::from([0xAB; 32]).to_string();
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

    #[test]
    fn v4_verification_state_honors_its_manager_scope() {
        use crate::discovery::V4PoolRowInput;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("verify-v4-manager.db");
        let seeded = seed_verification_database(&path);
        let (db, _state) = crate::fixture::FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v4", Address::repeat_byte(0xf1), None)
            .unwrap();
        let manager = Address::repeat_byte(0x55);
        db.upsert_pool_manager(manager, CHAIN, "uniswap_v4", None, exchange.id)
            .unwrap();
        let ids = db
            .upsert_v4_pools(
                CHAIN,
                &manager.to_checksum(None),
                1_000_000,
                &[V4PoolRowInput {
                    pool_hash: seeded.v4_hash.clone(),
                    hooks: Address::ZERO,
                    currency0_address: Address::repeat_byte(0x22),
                    currency1_address: Address::repeat_byte(0x33),
                    fee: 0,
                    tick_spacing: 200,
                }],
            )
            .unwrap();
        let second_id = ids[0];
        let ticks = HashMap::from([(200, tick(7, 7))]);
        db.upsert_v4_liquidity_positions(second_id, &ticks).unwrap();
        db.set_v4_liquidity_update_marker(second_id, SNAPSHOT_BLOCK, 0)
            .unwrap();

        let (handle, _state) = PoolUpdaterDb::open_read_only(&path).unwrap();
        let second = handle
            .for_v4_manager_verification(manager, true)
            .verification(|tx| tx.v4_verification_state(&seeded.v4_hash, CHAIN))
            .unwrap()
            .expect("the second manager's pool is committed");
        assert_eq!(second.state.pool_id, second_id);
        assert_eq!(second.state.tick_spacing, 200);
        assert_eq!(second.liquidity[&200].block, SNAPSHOT_BLOCK);

        let first = handle
            .for_v4_manager_verification(Address::repeat_byte(0x44), true)
            .verification(|tx| tx.v4_verification_state(&seeded.v4_hash, CHAIN))
            .unwrap()
            .expect("the first manager's pool is committed");
        assert_eq!(first.state.pool_id, seeded.v4_pool_id);
        assert_eq!(first.state.tick_spacing, 60);
        assert_eq!(first.liquidity[&120].block, SNAPSHOT_BLOCK);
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

    /// The resume snapshot is derived from per-pool cursors: only this chain's
    /// ACTIVE rows, ordered by name, reporting truthful counts and coverage
    /// while legacy exchange markers are ignored.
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
        {
            let conn = db.lock();
            conn.execute_batch(
                "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
                    (1, 1, '0x0000000000000000000000000000000000000001', 'T0', 'T0', 18),
                    (2, 1, '0x0000000000000000000000000000000000000002', 'T1', 'T1', 18);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (1, ?1, 1, 'uniswap_v3', 1, 2, ?2), (2, ?3, 1, 'sushiswap_v2', 1, 2, ?4)",
                rusqlite::params![
                    Address::repeat_byte(0xa1).to_checksum(None),
                    uniswap_v3.id,
                    Address::repeat_byte(0xa2).to_checksum(None),
                    sushiswap_v2.id
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pool_sync_cursors \
                 (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
                  synced_through_block, synced_through_hash) \
                 VALUES ('pool', 1, ?1, 'ready', 1000, ?2, 1000, ?2), \
                        ('pool', 2, ?3, 'pending', NULL, NULL, NULL, NULL)",
                rusqlite::params![
                    uniswap_v3.id,
                    B256::repeat_byte(0x11).to_string(),
                    sushiswap_v2.id
                ],
            )
            .unwrap();
        }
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
        assert_eq!(cursors[0].total, 1);
        assert_eq!(cursors[0].ready, 0);
        assert_eq!(cursors[0].incomplete, 1);
        assert_eq!(cursors[0].missing_cursor, 0);
        assert_eq!(cursors[0].min_synced_through, None);
        assert_eq!(cursors[1].total, 1);
        assert_eq!(cursors[1].ready, 1);
        assert_eq!(cursors[1].incomplete, 0);
        assert_eq!(cursors[1].missing_cursor, 0);
        assert_eq!(
            cursors[1].min_synced_through,
            Some(1_000),
            "per-pool coverage is reported from the exchange's ready cursor"
        );
        assert_eq!(cursors[1].max_synced_through, Some(1_000));
        assert_eq!(handle.exchange_resume_cursors(CHAIN + 2).unwrap(), []);
    }

    #[expect(clippy::doc_markdown)]
    /// Cursor-less registered subjects are counted pending/incomplete/missing_cursor
    /// by the resume read, and their unknown coverage makes the floor sticky NULL,
    /// agreeing with the shared subject-union view.
    #[test]
    #[expect(clippy::too_many_lines)]
    fn exchange_resume_states_include_cursor_less_subjects_and_sticky_floor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resume-cursorless.db");
        let (db, _state) = crate::fixture::FixtureDb::open_for_writes(&path).unwrap();
        let factory = Address::repeat_byte(0xf1);
        let v3 = db
            .upsert_exchange(CHAIN, "uniswap_v3", factory, None)
            .unwrap();
        let v4 = db
            .upsert_exchange(CHAIN, "uniswap_v4", factory, None)
            .unwrap();
        db.set_exchange_active(v3.id, true).unwrap();
        db.set_exchange_active(v4.id, true).unwrap();
        {
            let conn = db.lock();
            conn.execute_batch(
                "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
                    (1, 1, '0x0000000000000000000000000000000000000001', 'T0', 'T0', 18),
                    (2, 1, '0x0000000000000000000000000000000000000002', 'T1', 'T1', 18);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (1, ?1, 1, 'uniswap_v3', 1, 2, ?2), (2, ?3, 1, 'uniswap_v3', 1, 2, ?2)",
                rusqlite::params![
                    Address::repeat_byte(0xa1).to_checksum(None),
                    v3.id,
                    Address::repeat_byte(0xa2).to_checksum(None)
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
                 VALUES (1, ?1, 1, 'uniswap_v4', ?2)",
                rusqlite::params![Address::repeat_byte(0xb1).to_checksum(None), v4.id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO managed_pools (id, kind, manager_id) VALUES (1, 'uniswap_v4', 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pool_sync_cursors \
                 (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
                  synced_through_block, synced_through_hash) \
                 VALUES ('pool', 1, ?1, 'ready', 1000, ?2, 1000, ?2)",
                rusqlite::params![v3.id, B256::repeat_byte(0x11).to_string()],
            )
            .unwrap();
        }
        drop(db);

        let (handle, _state) = PoolUpdaterDb::open_read_only(&path).unwrap();
        let cursors = handle.exchange_resume_cursors(CHAIN).unwrap();
        assert_eq!(
            cursors
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            vec!["uniswap_v3", "uniswap_v4"]
        );
        assert_eq!(
            (
                cursors[0].total,
                cursors[0].ready,
                cursors[0].incomplete,
                cursors[0].missing_cursor
            ),
            (2, 1, 1, 1),
            "ready pool plus cursor-less pool"
        );
        assert_eq!(cursors[0].min_synced_through, None);
        assert_eq!(cursors[0].max_synced_through, Some(1_000));
        assert_eq!(
            (
                cursors[1].total,
                cursors[1].ready,
                cursors[1].incomplete,
                cursors[1].missing_cursor
            ),
            (1, 0, 1, 1),
            "the managed-V4 subject with no cursor row"
        );
        assert_eq!(cursors[1].min_synced_through, None);
        assert_eq!(cursors[1].max_synced_through, None);

        for (exchange_id, expected, view_expected) in [
            (v3.id, (2, 1, 1, 1, 1), (2, 1, 1, 1, 1, None, None)),
            (v4.id, (1, 1, 1, 0, 1), (1, 1, 1, 0, 1, None, None)),
        ] {
            let report = handle.pool_sync_report(exchange_id).unwrap();
            assert_eq!(
                (
                    report.total(),
                    report.pending(),
                    report.missing_cursor(),
                    report.ready(),
                    report.incomplete_count(),
                ),
                expected
            );
            assert_eq!(report.min_synced_through(), None);
            let conn = rusqlite::Connection::open(&path).unwrap();
            let view: (i64, i64, i64, i64, i64, Option<i64>, Option<i64>) = conn
                .query_row(
                    "SELECT total_pools, pending_pools, missing_cursor_pools, ready_pools, \
                            incomplete_pools, liquidity_coverage_floor, snapshot_floor \
                     FROM exchange_sync_status WHERE exchange_id = ?1",
                    rusqlite::params![exchange_id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                        ))
                    },
                )
                .unwrap();
            assert_eq!(
                view, view_expected,
                "resume and report agree with exchange_sync_status"
            );
        }
    }

    /// The canonical stored spelling of a V4 pool id: what `B256::to_string`
    /// writes into `uniswap_v4_pools.pool_hash`.
    fn v4_pool_id_text(byte: u8) -> String {
        B256::from([byte; 32]).to_string()
    }

    /// One committed V4 managed pool: `row` at `manager` on `chain`, answering the
    /// managed-pool id its reads and liquidity marker key by.
    fn seed_v4_pool_row(
        db: &crate::fixture::FixtureDb,
        chain: i64,
        manager: Address,
        row: &crate::discovery::V4PoolRowInput,
    ) -> i64 {
        let exchange = db
            .upsert_exchange(chain, "uniswap_v4", Address::repeat_byte(0xf1), None)
            .unwrap();
        db.upsert_pool_manager(manager, chain, "uniswap_v4", None, exchange.id)
            .unwrap();
        db.upsert_v4_pools(
            chain,
            &manager.to_checksum(None),
            1_000_000,
            std::slice::from_ref(row),
        )
        .unwrap()
        .pop()
        .unwrap()
    }

    fn v4_pool_row(
        pool_hash: &str,
        fee: i64,
        tick_spacing: i64,
    ) -> crate::discovery::V4PoolRowInput {
        crate::discovery::V4PoolRowInput {
            pool_hash: pool_hash.to_string(),
            hooks: Address::ZERO,
            currency0_address: Address::repeat_byte(0x22),
            currency1_address: Address::repeat_byte(0x33),
            fee,
            tick_spacing,
        }
    }

    /// A per-pool gate reads its own row: rows belonging to another manager on the
    /// same chain, or to the same manager on another chain, are never decoded, so
    /// their malformed identity, fees, or stamp cannot refuse it.
    #[test]
    fn a_v4_bootstrap_gate_reads_its_own_pool_past_unrelated_malformed_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v4-gate-isolation.db");
        let (db, _state) = crate::fixture::FixtureDb::open_for_writes(&path).unwrap();
        let manager = Address::repeat_byte(0x71);
        let pool_hash = v4_pool_id_text(0xa1);

        let managed_id = seed_v4_pool_row(&db, CHAIN, manager, &v4_pool_row(&pool_hash, 500, 60));
        db.set_v4_liquidity_update_marker(managed_id, SNAPSHOT_BLOCK, 4)
            .unwrap();

        let asymmetric = seed_v4_pool_row(
            &db,
            CHAIN,
            Address::repeat_byte(0x72),
            &v4_pool_row(&v4_pool_id_text(0xa2), 500, 10),
        );
        let unparseable = seed_v4_pool_row(
            &db,
            CHAIN,
            Address::repeat_byte(0x73),
            &v4_pool_row(&v4_pool_id_text(0xa3), 500, 10),
        );
        let foreign_chain = seed_v4_pool_row(
            &db,
            CHAIN + 1,
            manager,
            &v4_pool_row(&v4_pool_id_text(0xa4), 500, 10),
        );
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE uniswap_v4_pools SET fee_currency1 = fee_currency0 + 1 \
                 WHERE managed_pool_id = ?1",
                [asymmetric],
            )
            .unwrap();
            conn.execute(
                "UPDATE uniswap_v4_pools SET pool_hash = 'not-a-pool-id' WHERE managed_pool_id = ?1",
                [unparseable],
            )
            .unwrap();
            conn.execute(
                "UPDATE uniswap_v4_pools SET liquidity_update_block = 5, \
                 liquidity_update_log_index = NULL WHERE managed_pool_id = ?1",
                [foreign_chain],
            )
            .unwrap();
        }

        let handle = PoolUpdaterDb::borrow_fixture(&db);
        let state = handle
            .v4_pool_bootstrap_state(CHAIN, manager, &pool_hash)
            .unwrap()
            .expect("a correctly committed pool answers past the chain's malformed rows");
        assert_eq!(state.manager, manager);
        assert_eq!(state.key.pool_hash, pool_hash);
        assert_eq!(state.key.fee, 500);
        assert_eq!(state.key.tick_spacing, 60);
        assert_eq!(state.state.pool_id, managed_id);
        assert_eq!(state.state.snapshot_block(), SNAPSHOT_BLOCK);
        assert!(
            handle
                .v4_pool_bootstrap_state(CHAIN, manager, &v4_pool_id_text(0xa4))
                .unwrap()
                .is_none(),
            "a pool id committed on another chain is not this chain's answer"
        );

        assert!(
            matches!(
                handle.v4_pool_bootstrap_states(CHAIN),
                Err(DbError::Decode(_))
            ),
            "the malformed rows are real: the whole-chain prefetch still refuses them"
        );
    }

    /// Scoping the read does not weaken duplicate detection: two rows for one
    /// `(PoolManager, PoolId)` stay a malformed identity, while another manager's
    /// ordinary row is untouched by them.
    #[test]
    fn a_v4_bootstrap_gate_still_refuses_duplicate_rows_at_its_own_manager() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v4-gate-duplicates.db");
        let (db, _state) = crate::fixture::FixtureDb::open_for_writes(&path).unwrap();
        let manager = Address::repeat_byte(0x74);
        let other_manager = Address::repeat_byte(0x75);
        let pool_hash = v4_pool_id_text(0xb1);

        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v4", Address::repeat_byte(0xf1), None)
            .unwrap();
        db.upsert_pool_manager(manager, CHAIN, "uniswap_v4", None, exchange.id)
            .unwrap();
        // A duplicate identity is no longer PRODUCIBLE through the batch writer
        // (the identity record forbids it) — that is what this card fixes. The read
        // gate below defends against LEGACY state, so after one legitimate row the
        // fixture adds the second base+detail pair the way such a file holds it:
        // by hand, with no identity record.
        let row = v4_pool_row(&pool_hash, 500, 60);
        db.upsert_v4_pools(CHAIN, &manager.to_checksum(None), 1_000_000, &[row])
            .unwrap();
        {
            let conn = db.lock();
            let (manager_id, currency0_id, currency1_id): (i64, i64, i64) = conn
                .query_row(
                    "SELECT m.manager_id, v4.currency0_id, v4.currency1_id \
                     FROM uniswap_v4_pools v4 JOIN managed_pools m ON m.id = v4.managed_pool_id \
                     WHERE v4.pool_hash = ?1",
                    rusqlite::params![pool_hash],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            conn.execute(
                "INSERT INTO managed_pools (kind, manager_id) VALUES ('uniswap_v4', ?1)",
                rusqlite::params![manager_id],
            )
            .unwrap();
            let duplicate = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, \
                 currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, 1000000, 60)",
                rusqlite::params![
                    duplicate,
                    pool_hash,
                    Address::repeat_byte(1).to_checksum(None),
                    currency0_id,
                    currency1_id
                ],
            )
            .unwrap();
        }
        let sibling_hash = v4_pool_id_text(0xb2);
        let sibling = seed_v4_pool_row(
            &db,
            CHAIN,
            other_manager,
            &v4_pool_row(&sibling_hash, 500, 10),
        );

        let handle = PoolUpdaterDb::borrow_fixture(&db);
        let refused = handle.v4_pool_bootstrap_state(CHAIN, manager, &pool_hash);
        assert!(
            matches!(&refused, Err(DbError::Decode(message)) if message.contains("duplicate rows")),
            "two rows at one manager are a malformed identity: {refused:?}"
        );
        let answer = handle
            .v4_pool_bootstrap_state(CHAIN, other_manager, &sibling_hash)
            .unwrap()
            .expect("the sibling manager's single row still answers");
        assert_eq!(answer.state.pool_id, sibling);
    }

    /// A pool id is one half of a `(PoolManager, PoolId)` identity: the same id at
    /// two managers keeps each manager's own identity, tick spacing, and stamp.
    #[test]
    fn a_v4_bootstrap_gate_keeps_the_same_pool_id_at_two_managers_separate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v4-gate-two-managers.db");
        let (db, _state) = crate::fixture::FixtureDb::open_for_writes(&path).unwrap();
        let manager_a = Address::repeat_byte(0x76);
        let manager_b = Address::repeat_byte(0x77);
        let pool_hash = v4_pool_id_text(0xc1);

        let a = seed_v4_pool_row(&db, CHAIN, manager_a, &v4_pool_row(&pool_hash, 500, 60));
        db.set_v4_liquidity_update_marker(a, SNAPSHOT_BLOCK, 1)
            .unwrap();
        let b = seed_v4_pool_row(&db, CHAIN, manager_b, &v4_pool_row(&pool_hash, 0, 10));

        let handle = PoolUpdaterDb::borrow_fixture(&db);
        let state_a = handle
            .v4_pool_bootstrap_state(CHAIN, manager_a, &pool_hash)
            .unwrap()
            .expect("A's row");
        assert_eq!(state_a.manager, manager_a);
        assert_eq!(state_a.state.pool_id, a);
        assert_eq!(state_a.key.fee, 500);
        assert_eq!(state_a.key.tick_spacing, 60);
        assert_eq!(state_a.state.snapshot_block(), SNAPSHOT_BLOCK);

        let state_b = handle
            .v4_pool_bootstrap_state(CHAIN, manager_b, &pool_hash)
            .unwrap()
            .expect("B's row, at the same pool id");
        assert_eq!(state_b.manager, manager_b);
        assert_eq!(state_b.state.pool_id, b);
        assert_eq!(state_b.key.fee, 0);
        assert_eq!(state_b.key.tick_spacing, 10);
        assert!(
            state_b.state.last_update.is_none(),
            "B's row is still bootstrap-staged while A's map is stamped"
        );

        assert!(
            handle
                .v4_pool_bootstrap_state(CHAIN, Address::repeat_byte(0x78), &pool_hash)
                .unwrap()
                .is_none(),
            "a manager that owns no pool never answers another manager's row"
        );
        assert!(
            handle
                .v4_pool_bootstrap_state(CHAIN + 1, manager_a, &pool_hash)
                .unwrap()
                .is_none(),
            "the same manager address on another chain is a different pool"
        );
    }

    /// The scoped read and the whole-chain prefetch decode one row through one
    /// body: a staged row (no stamp) and a current row (stamped) answer the same
    /// fields either way.
    #[test]
    fn a_v4_bootstrap_gate_answers_staged_and_current_rows_like_the_whole_map() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v4-gate-staged-current.db");
        let (db, _state) = crate::fixture::FixtureDb::open_for_writes(&path).unwrap();
        let staged_manager = Address::repeat_byte(0x79);
        let current_manager = Address::repeat_byte(0x7a);
        let staged_hash = v4_pool_id_text(0xd1);
        let current_hash = v4_pool_id_text(0xd2);

        let staged = seed_v4_pool_row(
            &db,
            CHAIN,
            staged_manager,
            &v4_pool_row(&staged_hash, 500, 60),
        );
        let current = seed_v4_pool_row(
            &db,
            CHAIN,
            current_manager,
            &v4_pool_row(&current_hash, 3_000, 1),
        );
        db.set_v4_liquidity_update_marker(current, SNAPSHOT_BLOCK, 7)
            .unwrap();

        let handle = PoolUpdaterDb::borrow_fixture(&db);
        let prefetched = handle.v4_pool_bootstrap_states(CHAIN).unwrap();
        for (manager, hash) in [
            (staged_manager, staged_hash.as_str()),
            (current_manager, current_hash.as_str()),
        ] {
            let single = handle
                .v4_pool_bootstrap_state(CHAIN, manager, hash)
                .unwrap()
                .expect("the gate answers the committed row");
            let pooled = prefetched
                .get(&(manager, hash.parse::<B256>().unwrap()))
                .expect("the prefetch keyed the same row");
            assert_eq!(single.manager, pooled.manager);
            assert_eq!(single.key.pool_hash, pooled.key.pool_hash);
            assert_eq!(single.key.hooks, pooled.key.hooks);
            assert_eq!(single.key.currency0_address, pooled.key.currency0_address);
            assert_eq!(single.key.currency1_address, pooled.key.currency1_address);
            assert_eq!(single.key.fee, pooled.key.fee);
            assert_eq!(single.key.tick_spacing, pooled.key.tick_spacing);
            assert_eq!(single.state.pool_id, pooled.state.pool_id);
            assert_eq!(single.state.tick_spacing, pooled.state.tick_spacing);
            let single_stamp = single.state.last_update;
            let pooled_stamp = pooled.state.last_update;
            assert_eq!(
                single_stamp.is_none(),
                pooled_stamp.is_none(),
                "the two reads disagree on whether the row is staged"
            );
            if let (Some(left), Some(right)) = (single_stamp, pooled_stamp) {
                assert_eq!(left.block, right.block);
                assert_eq!(left.log_index, right.log_index);
            }
        }

        assert_eq!(
            handle
                .v4_pool_bootstrap_state(CHAIN, staged_manager, &staged_hash)
                .unwrap()
                .unwrap()
                .state
                .pool_id,
            staged
        );
        assert!(
            handle
                .v4_pool_bootstrap_state(CHAIN, staged_manager, &staged_hash)
                .unwrap()
                .unwrap()
                .state
                .last_update
                .is_none(),
            "a bootstrap-staged row answers with no stamp"
        );
        assert_eq!(
            handle
                .v4_pool_bootstrap_state(CHAIN, current_manager, &current_hash)
                .unwrap()
                .unwrap()
                .state
                .snapshot_block(),
            SNAPSHOT_BLOCK
        );
    }

    /// The exact-text query is the fast path; a hash stored in another case is
    /// reached by the miss-only folded retry, so the row still answers and carries
    /// its STORED spelling for the caller's identity comparison.
    #[test]
    fn a_v4_bootstrap_gate_reaches_a_hash_stored_in_another_case_after_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v4-gate-hash-case.db");
        let (db, _state) = crate::fixture::FixtureDb::open_for_writes(&path).unwrap();
        let manager = Address::repeat_byte(0x7b);
        let canonical = v4_pool_id_text(0xe1);
        let stored = canonical.to_uppercase();

        // The writer stores the canonical lowercase text, so a mixed-case row is
        // reachable only for a database written before that spelling was fixed.
        let managed_id = seed_v4_pool_row(&db, CHAIN, manager, &v4_pool_row(&canonical, 500, 60));
        db.set_v4_liquidity_update_marker(managed_id, SNAPSHOT_BLOCK, 2)
            .unwrap();
        db.lock()
            .execute(
                "UPDATE uniswap_v4_pools SET pool_hash = ?1 WHERE managed_pool_id = ?2",
                rusqlite::params![stored, managed_id],
            )
            .unwrap();

        let handle = PoolUpdaterDb::borrow_fixture(&db);
        let state = handle
            .v4_pool_bootstrap_state(CHAIN, manager, &canonical)
            .unwrap()
            .expect("the folded retry finds the row the exact match misses");
        assert_eq!(
            state.key.pool_hash, stored,
            "the answer carries the stored spelling, so the caller's identity comparison sees it"
        );
        assert_eq!(state.state.pool_id, managed_id);
        assert_eq!(state.state.snapshot_block(), SNAPSHOT_BLOCK);
        assert!(
            handle
                .v4_pool_bootstrap_state(CHAIN, manager, &v4_pool_id_text(0xe2))
                .unwrap()
                .is_none(),
            "the folded retry stays scoped to the manager and the asked-for id"
        );
    }
}
