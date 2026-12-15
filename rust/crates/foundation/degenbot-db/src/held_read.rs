//! The policy-marked held read: ONE frozen WAL cut, shared by every holder,
//! released only after the last holder lets go.
//!
//! A boot view is the DB cut a process reads for a long stretch — the snapshot
//! seed block `S` plus every per-pool tick map and every coherence-checked
//! aggregate read behind it. `SQLite` WAL gives that for free once the reads
//! share one transaction, and [`HeldRead`] owns exactly that transaction: it
//! opens one connection with `query_only=on`, issues `BEGIN` once, takes the
//! database's shared maintenance participation ([`ParticipantGuard`]) for its
//! whole lifetime, and answers every read through a typed door that re-enters
//! that one transaction. A later writer commit is a valid later writer commit:
//! it never invalidates, advances, or perturbs the frozen cut.
//!
//! The doors are the M1.5e aggregates, not raw handles: a [`PoolSnapshot`], a
//! [`TokenCatalog`], a [`PathGraph`], and a [`PoolConstructionInput`] with the
//! exact status of every scope it belongs to. Each is the same body the
//! closure-scoped [`crate::read_session::ReadSession`] runs, so a held read and
//! a one-shot session answer identical values; the only difference is lifetime.
//! There is no connection, transaction, or raw snapshot handle to escape with,
//! and no write or RPC capability on these types at all.
//!
//! # Sharing and teardown
//!
//! The OWNER ([`HeldRead`]) is the one handle that may release the cut. A reader
//! asks it for a [`HeldReadHolder`] with [`HeldRead::acquire`]; every holder
//! shares the same transaction, so any number of concurrent holders read exactly
//! one cut, and each holder's drop is what the owner counts.
//!
//! [`HeldRead::close`] refuses new holders first, so the holder count can only
//! fall from that instant — a holder cannot appear mid-drain — then waits for
//! the count to reach zero inside a bounded exponential-backoff drain
//! ([`HOLDER_DRAIN_BUDGET`]) before issuing `COMMIT`. A holder that outlives the
//! budget is a loud [`HeldReadCloseError::HoldersHeld`], never a commit under a
//! live reader and never a silent release: the transaction stays uncommitted
//! and rolls back when the last holder drops. Explicit close is idempotent, and
//! `Drop` takes the same path.
//!
//! From the instant a close starts, every door on every handle — the owner's and
//! each existing holder's — refuses [`ReadError::HeldReadClosed`]: a draining
//! cut, and then a released one, is not the fenced frozen view a door promises,
//! so no door answers live unfenced rows. A read already executing when the
//! close begins still finishes before the `COMMIT`: a door takes the
//! connection lock before it checks the closed flag, and the close sets that
//! flag before it waits for the same lock.
//!
//! # The policy boundary
//!
//! The owner is policy-marked: a held read is an [`Observe`] read, and the
//! marker says so in the type. A policy that admits judges evidence acquired
//! for one closure, so no held read can be a [`RequireCurrent`] or
//! [`RequireFinalized`] session — the doors below exist only for [`Observe`],
//! and there is no constructor for any other marker.
//!
//! ```compile_fail
//! use degenbot_db::held_read::HeldRead;
//! use degenbot_db::read_session::RequireCurrent;
//! use std::path::Path;
//!
//! fn boot() -> HeldRead<RequireCurrent> {
//!     HeldRead::open(Path::new("/state/db/degenbot.db")).unwrap().0
//! }
//! ```
//!
//! An [`Observe`] held read is not a [`RequireCurrent`] session:
//!
//! ```compile_fail
//! use degenbot_db::held_read::HeldRead;
//! use degenbot_db::read_session::Observe;
//!
//! fn admitted_status(held: &HeldRead<Observe>) {
//!     held.current_status();
//! }
//! ```
//!
//! No raw handle escapes: the doors are the only way in.
//!
//! ```compile_fail
//! use degenbot_db::held_read::HeldRead;
//! use degenbot_db::read_session::Observe;
//!
//! fn raw(held: &HeldRead<Observe>) {
//!     let _connection = held.connection();
//! }
//! ```

use std::collections::HashMap;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rusqlite::Connection;

use degenbot_core::{op_info, op_warn};

use crate::error::DbError;
use crate::maintenance::ParticipantGuard;
use crate::migrate::{ensure_schema_at_open, SchemaState};
use crate::pragma::apply_open_pragmas;
use crate::read::{exchange_clocks_on_conn, ExchangeClocks, ExchangeFamily, FamilyAnchor};
use crate::read_session::now_ms;
use crate::read_session::{
    exchange_statuses_on, path_graph_on, pool_construction_input_on, token_catalog_on,
    ExchangeStatuses, Observation, Observe, PathGraph, Policy, PoolConstructionInput, PoolRef,
    PoolSnapshot, ReadError, TokenCatalog,
};
use crate::sync::identity::ProjectionId;
use crate::sync::registry::RunRegistry;

/// How long [`HeldRead::close`] waits for the holders still reading before it
/// refuses.
///
/// The wait is a drain, not a deadline in the normal case: a holder lives for
/// one unit of work. The budget exists so a genuinely stuck holder becomes a
/// loud refusal instead of a wedged teardown.
pub const HOLDER_DRAIN_BUDGET: Duration = Duration::from_secs(30);

/// The first drain probe interval.
const DRAIN_PROBE_START: Duration = Duration::from_millis(1);

/// The largest drain probe interval.
const DRAIN_PROBE_MAX: Duration = Duration::from_millis(25);

/// The `SQLite` path an in-memory database opens under.
const IN_MEMORY: &str = ":memory:";

/// Why a held read's close did not release its frozen cut.
#[derive(Debug, thiserror::Error)]
pub enum HeldReadCloseError {
    /// The drain budget expired with holders still reading, so the transaction
    /// was left uncommitted rather than committing under a live reader.
    #[error(
        "the held read still has {held} holder(s) after the {budget_ms}ms drain budget — the read transaction was not committed"
    )]
    HoldersHeld {
        /// How many holders were still registered when the budget expired.
        held: usize,
        /// The budget the drain waited out, in milliseconds.
        budget_ms: u64,
    },

    /// The `COMMIT` that releases the cut failed.
    #[error(transparent)]
    Db(#[from] DbError),
}

/// The one frozen boot view a process reads: one held read transaction, shared
/// maintenance participation, and typed doors over both.
///
/// See the module documentation for the holder protocol; [`HeldRead::acquire`]
/// is the only way a reader joins the cut, and [`HeldRead::close`] is the only
/// way it is released. Every door on this handle refuses
/// [`ReadError::HeldReadClosed`] once a close has started.
pub struct HeldRead<P: Policy> {
    inner: Arc<Inner>,
    _policy: PhantomData<fn() -> P>,
}

/// One tracked reader of a [`HeldRead`]'s frozen cut, released on drop.
///
/// A holder keeps the cut alive — and keeps the owner's close from committing —
/// until it drops. It reads through the same typed doors the owner does, and it
/// can neither close the cut nor hand out another holder. Its doors refuse
/// [`ReadError::HeldReadClosed`] from the instant a close starts, so a holder
/// that outlives the drain cannot keep reading a draining cut.
pub struct HeldReadHolder<P: Policy> {
    inner: Arc<Inner>,
    _policy: PhantomData<fn() -> P>,
}

/// The state every handle shares: the held transaction, the database it belongs
/// to, the participation hold that fences maintenance off it for the cut's
/// lifetime, and the holder bookkeeping the close drains.
struct Inner {
    connection: Mutex<Connection>,
    database: PathBuf,
    /// The bot chain this cut was opened for. Pool-map admission and map/update
    /// reads use this chain and never fall back to an address-only query.
    expected_chain: Option<i64>,
    /// The immutable per-chain family anchors computed once inside this frozen
    /// cut and reused by every held pool-map admission read.
    clocks_cache: Mutex<HashMap<i64, ExchangeClocks>>,
    participation: Mutex<Option<ParticipantGuard>>,
    holders: Mutex<Holders>,
    teardown: Mutex<()>,
    #[cfg(test)]
    anchor_computations: std::sync::atomic::AtomicUsize,
}

/// The holder book: whether the cut is still admitting readers, whether it has
/// been released, and how many tracked holders are reading it.
struct Holders {
    closed: bool,
    committed: bool,
    held: usize,
}

impl<P: Policy> HeldRead<P> {
    /// A tracked holder of this cut, or `None` once a close has started.
    ///
    /// The close refuses new holders before it drains, so a holder answered
    /// here is one the drain waits for: no untracked clone exists to bypass it.
    #[must_use]
    pub fn acquire(&self) -> Option<HeldReadHolder<P>> {
        let mut holders = self.inner.holders.lock();
        if holders.closed {
            return None;
        }
        holders.held += 1;
        drop(holders);
        Some(HeldReadHolder {
            inner: Arc::clone(&self.inner),
            _policy: PhantomData,
        })
    }

    /// Whether this cut has stopped admitting holders (a close has started or
    /// finished).
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner.holders.lock().closed
    }

    /// Refuse new holders, drain the ones reading, and commit the held read
    /// transaction.
    ///
    /// Returns `Ok(())` when the cut is released; a second call on a released
    /// handle answers the same `Ok(())` — close is idempotent.
    ///
    /// # Errors
    ///
    /// [`HeldReadCloseError::HoldersHeld`] when the drain budget expires with a
    /// holder still reading (the transaction stays uncommitted), and
    /// [`HeldReadCloseError::Db`] when the `COMMIT` fails.
    pub fn close(&self) -> Result<(), HeldReadCloseError> {
        self.inner.close(HOLDER_DRAIN_BUDGET)
    }
}

impl<P: Policy> Drop for HeldRead<P> {
    fn drop(&mut self) {
        match self.inner.close(HOLDER_DRAIN_BUDGET) {
            Ok(()) => op_info!(domain = state, "held read released its frozen cut on drop"),
            Err(error) => op_warn!(
                domain = state,
                error = %error,
                "held read left its read transaction uncommitted on drop"
            ),
        }
    }
}

impl<P: Policy> Drop for HeldReadHolder<P> {
    fn drop(&mut self) {
        let mut holders = self.inner.holders.lock();
        holders.held = holders.held.saturating_sub(1);
    }
}

impl<P: Policy> HeldReadHolder<P> {
    /// Serve a cached-read hit only while the cut is still open.
    ///
    /// The closed flag is read under the same holder mutex `close` uses to set
    /// it before draining, so once a close starts no cached hit can return:
    /// the caller gets [`ReadError::HeldReadClosed`] exactly like a live door.
    ///
    /// # Errors
    ///
    /// [`ReadError::HeldReadClosed`] once a close has started.
    pub fn with_open<T>(&self, read: impl FnOnce() -> T) -> Result<T, ReadError> {
        let holders = self.inner.holders.lock();
        if holders.closed {
            return Err(ReadError::HeldReadClosed);
        }
        Ok(read())
    }
}

impl Inner {
    fn close(&self, budget: Duration) -> Result<(), HeldReadCloseError> {
        let _teardown = self.teardown.lock();
        {
            let mut holders = self.holders.lock();
            if holders.committed {
                return Ok(());
            }
            // Refusing new holders first is what makes the drain answerable:
            // from here the count is monotone downward.
            holders.closed = true;
        }
        let held = self.drain(budget);
        if held > 0 {
            return Err(HeldReadCloseError::HoldersHeld {
                held,
                budget_ms: u64::try_from(budget.as_millis()).unwrap_or(u64::MAX),
            });
        }
        self.connection
            .lock()
            .execute_batch("COMMIT;")
            .map_err(DbError::from)?;
        self.holders.lock().committed = true;
        // The cut is released, so its participation hold is released with it:
        // from here exclusive maintenance may take the database.
        drop(self.participation.lock().take());
        Ok(())
    }

    /// Wait until no holder is registered, answering the number still held when
    /// the budget expires.
    fn drain(&self, budget: Duration) -> usize {
        let started = Instant::now();
        let mut probe = DRAIN_PROBE_START;
        loop {
            let held = self.holders.lock().held;
            if held == 0 {
                return 0;
            }
            let elapsed = started.elapsed();
            if elapsed >= budget {
                return held;
            }
            std::thread::sleep(probe.min(budget.saturating_sub(elapsed)));
            probe = (probe * 2).min(DRAIN_PROBE_MAX);
        }
    }

    /// Run one door against the held transaction.
    ///
    /// The connection lock is taken BEFORE the closed check, and `close` sets
    /// `closed` before it blocks on that same lock for its `COMMIT`: a read
    /// already executing when a close begins finishes before the commit, and no
    /// read can begin afterwards. The door refuses
    /// [`ReadError::HeldReadClosed`] rather than reading a transaction that is
    /// draining, released, or unfenced.
    fn read<R>(
        &self,
        read: impl FnOnce(&Connection) -> Result<R, ReadError>,
    ) -> Result<R, ReadError> {
        let connection = self.connection.lock();
        if self.holders.lock().closed {
            return Err(ReadError::HeldReadClosed);
        }
        read(&connection)
    }

    fn pool_snapshot(&self, pool: &PoolRef) -> Result<Option<PoolSnapshot>, ReadError> {
        self.pool_snapshot_scoped(self.expected_chain, pool)
    }

    fn pool_snapshot_for_chain(
        &self,
        chain_id: i64,
        pool: &PoolRef,
    ) -> Result<Option<PoolSnapshot>, ReadError> {
        self.pool_snapshot_scoped(Some(chain_id), pool)
    }

    fn pool_snapshot_scoped(
        &self,
        requested_chain: Option<i64>,
        pool: &PoolRef,
    ) -> Result<Option<PoolSnapshot>, ReadError> {
        let chain_id = match (self.expected_chain, requested_chain) {
            (Some(expected), Some(requested)) if expected != requested => {
                return self.read(|_| Ok(None));
            }
            (Some(expected), _) => expected,
            (None, Some(requested)) => requested,
            (None, None) => {
                let Some(unique) = self.read(|connection| {
                    Ok(crate::read_session::held_pool_chain_unique_on_conn(
                        connection, pool,
                    )?)
                })?
                else {
                    return Ok(None);
                };
                unique
            }
        };
        let clocks = self.exchange_clocks(chain_id)?;
        if !clocks.snapshot_proven() {
            return Ok(None);
        }
        self.read(|connection| {
            crate::read_session::held_pool_snapshot_on(connection, chain_id, clocks, pool)
        })
    }

    fn token_catalog(&self, chain_id: i64) -> Result<TokenCatalog, ReadError> {
        self.read(|connection| token_catalog_on(connection, chain_id))
    }

    fn path_graph(
        &self,
        chain_id: i64,
        pool_kinds: &[crate::PoolKind],
        min_degree: u32,
    ) -> Result<PathGraph, ReadError> {
        self.read(|connection| path_graph_on(connection, chain_id, pool_kinds, min_degree))
    }

    fn exchange_clocks(&self, chain_id: i64) -> Result<ExchangeClocks, ReadError> {
        let connection = self.connection.lock();
        if self.holders.lock().closed {
            return Err(ReadError::HeldReadClosed);
        }
        if let Some(clocks) = self.clocks_cache.lock().get(&chain_id).copied() {
            return Ok(clocks);
        }
        let clocks = exchange_clocks_on_conn(&connection, chain_id)?;
        #[cfg(test)]
        self.anchor_computations
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.clocks_cache.lock().insert(chain_id, clocks);
        Ok(clocks)
    }

    fn exchange_statuses(
        &self,
        scopes: &[ProjectionId],
        observation: Observation,
        now_ms: i64,
    ) -> Result<ExchangeStatuses, ReadError> {
        let registry = RunRegistry::new(&self.database)?;
        self.read(|connection| {
            exchange_statuses_on(
                connection,
                &registry,
                &self.database,
                scopes,
                observation,
                now_ms,
            )
        })
    }

    fn pool_construction_input(
        &self,
        chain_id: i64,
        exchange_scopes: &[ProjectionId],
        observation: Observation,
        now_ms: i64,
    ) -> Result<PoolConstructionInput, ReadError> {
        let registry = RunRegistry::new(&self.database)?;
        self.read(|connection| {
            pool_construction_input_on(
                connection,
                &registry,
                &self.database,
                chain_id,
                exchange_scopes,
                observation,
                now_ms,
            )
        })
    }
}

impl HeldRead<Observe> {
    /// Open the frozen cut over `path`: the database's shared maintenance
    /// participation, one read-only connection, and one deferred read
    /// transaction begun before this returns. The cut itself is established at
    /// the first read inside it.
    ///
    /// # Errors
    ///
    /// [`DbError::MaintenanceHeld`] when a maintenance operation holds the
    /// database's fence, [`DbError::Sqlite`] on a connection/PRAGMA/DDL failure,
    /// and [`DbError::UnrecognizedSchema`] for an unrecognized file.
    pub fn open(path: &Path) -> Result<(Self, SchemaState), DbError> {
        Self::open_with(path, None)
    }

    /// Open the frozen cut bound to the bot's expected `chain_id`: every held
    /// pool snapshot admits and reads maps/update clocks for that chain only,
    /// so duplicate pool identities on another chain can neither drive
    /// admission nor leak ticks.
    ///
    /// # Errors
    ///
    /// Same open errors as [`Self::open`].
    pub fn open_for_chain(path: &Path, chain_id: i64) -> Result<(Self, SchemaState), DbError> {
        Self::open_with(path, Some(chain_id))
    }

    /// Open the frozen cut over an in-memory database (tests, and a consumer
    /// with no file to read). An in-memory database has no file to fence, so it
    /// takes no maintenance participation.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a connection/PRAGMA/DDL failure.
    pub fn open_in_memory() -> Result<(Self, SchemaState), DbError> {
        Self::open_with(Path::new(IN_MEMORY), None)
    }

    fn open_with(path: &Path, expected_chain: Option<i64>) -> Result<(Self, SchemaState), DbError> {
        let in_memory = path == Path::new(IN_MEMORY);
        let participant = if in_memory {
            None
        } else {
            Some(ParticipantGuard::acquire(path)?)
        };
        let database = if in_memory {
            Path::new(IN_MEMORY).to_path_buf()
        } else {
            crate::ops::canonical_database_path(path)?
        };
        let (connection, state) = open_held_connection(path)?;
        Ok((
            Self {
                inner: Arc::new(Inner {
                    connection: Mutex::new(connection),
                    database,
                    expected_chain,
                    clocks_cache: Mutex::new(HashMap::new()),
                    participation: Mutex::new(participant),
                    holders: Mutex::new(Holders {
                        closed: false,
                        committed: false,
                        held: 0,
                    }),
                    teardown: Mutex::new(()),
                    #[cfg(test)]
                    anchor_computations: std::sync::atomic::AtomicUsize::new(0),
                }),
                _policy: PhantomData,
            },
            state,
        ))
    }

    /// Both exchange families' conservative per-pool coverage anchors, read
    /// inside this one transaction — the coherent pair the snapshot seed block
    /// spends; legacy exchange-marker metadata is not consulted.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails.
    pub fn exchange_clocks(&self, chain_id: i64) -> Result<ExchangeClocks, ReadError> {
        self.inner.exchange_clocks(chain_id)
    }

    /// The full three-state family anchor for `chain_id` + `family`, read
    /// inside this cut.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails.
    pub fn family_anchor(
        &self,
        chain_id: i64,
        family: ExchangeFamily,
    ) -> Result<FamilyAnchor, ReadError> {
        Ok(self.inner.exchange_clocks(chain_id)?.anchor(family))
    }

    /// The snapshot seed block `S = min(proven V3, proven V4)` this cut froze,
    /// derived from per-pool cursor coverage inside this one transaction (no
    /// legacy exchange-marker read). An absent family contributes nothing; a
    /// non-empty unproven family vetoes the seed (`None`), and this cut then
    /// bypasses per-pool DB maps so the resume is a genuine chain cold start.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails, or when a stored per-pool coverage
    /// block is negative (invalid DB state).
    pub fn snapshot_seed_block(&self, chain_id: i64) -> Result<Option<u64>, ReadError> {
        Ok(self.inner.exchange_clocks(chain_id)?.seed_block()?)
    }

    /// One pool's coherent liquidity state, read inside this cut for the
    /// expected chain bound at open (or a unique chain for an unbound cut).
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails or a stored column does not decode.
    pub fn pool_snapshot(&self, pool: &PoolRef) -> Result<Option<PoolSnapshot>, ReadError> {
        self.inner.pool_snapshot(pool)
    }

    /// One pool's coherent liquidity state for an explicit chain. A cut bound
    /// to a different chain refuses (`None`) rather than reading the other
    /// chain's ticks.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails or a stored column does not decode.
    pub fn pool_snapshot_for_chain(
        &self,
        chain_id: i64,
        pool: &PoolRef,
    ) -> Result<Option<PoolSnapshot>, ReadError> {
        self.inner.pool_snapshot_for_chain(chain_id, pool)
    }

    #[cfg(test)]
    pub(crate) fn anchor_computation_count(&self) -> usize {
        self.inner
            .anchor_computations
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// One chain's coherent token catalog, read inside this cut.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails or a stored column does not decode.
    pub fn token_catalog(&self, chain_id: i64) -> Result<TokenCatalog, ReadError> {
        self.inner.token_catalog(chain_id)
    }

    /// One chain's coherent path graph, read inside this cut.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails, a stored column does not decode, or
    /// a `pools.kind` is outside the vocabulary the graph can represent.
    pub fn path_graph(
        &self,
        chain_id: i64,
        pool_kinds: &[crate::PoolKind],
        min_degree: u32,
    ) -> Result<PathGraph, ReadError> {
        self.inner.path_graph(chain_id, pool_kinds, min_degree)
    }

    /// The exact status of every requested pool-exchange scope, read inside this
    /// cut against `observation`.
    ///
    /// # Errors
    ///
    /// [`ReadError::Scope`] when a scope is foreign to this database, is not a
    /// pool exchange, or sits on another chain, and [`ReadError::Sync`] when a
    /// registry read or fence probe fails.
    pub fn exchange_statuses(
        &self,
        scopes: &[ProjectionId],
        observation: Observation,
    ) -> Result<ExchangeStatuses, ReadError> {
        self.inner.exchange_statuses(scopes, observation, now_ms())
    }

    /// One chain's construction input — discovery rows, token catalog, and the
    /// exact status of every scope in `exchange_scopes` — read inside this cut.
    ///
    /// # Errors
    ///
    /// [`ReadError::Scope`] when a scope is foreign to this database, is not a
    /// pool exchange, or names another chain, [`ReadError::Sync`] when a registry
    /// read or fence probe fails, and [`ReadError::Db`] when a discovery or token
    /// query fails.
    pub fn pool_construction_input(
        &self,
        chain_id: i64,
        exchange_scopes: &[ProjectionId],
        observation: Observation,
    ) -> Result<PoolConstructionInput, ReadError> {
        self.inner
            .pool_construction_input(chain_id, exchange_scopes, observation, now_ms())
    }

    /// [`Self::exchange_statuses`] against an explicit clock, so a test can
    /// place the evidence and the heartbeat judgment at one instant.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::exchange_statuses`].
    #[cfg(test)]
    pub(crate) fn exchange_statuses_at(
        &self,
        scopes: &[ProjectionId],
        observation: Observation,
        now_ms: i64,
    ) -> Result<ExchangeStatuses, ReadError> {
        self.inner.exchange_statuses(scopes, observation, now_ms)
    }

    /// [`Self::pool_construction_input`] against an explicit clock.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::pool_construction_input`].
    #[cfg(test)]
    pub(crate) fn pool_construction_input_at(
        &self,
        chain_id: i64,
        exchange_scopes: &[ProjectionId],
        observation: Observation,
        now_ms: i64,
    ) -> Result<PoolConstructionInput, ReadError> {
        self.inner
            .pool_construction_input(chain_id, exchange_scopes, observation, now_ms)
    }

    /// [`Self::close`] against an explicit drain budget, so a test can observe
    /// the bounded refusal without waiting a full budget.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::close`].
    #[cfg(test)]
    pub(crate) fn close_within(&self, budget: Duration) -> Result<(), HeldReadCloseError> {
        self.inner.close(budget)
    }
}

impl HeldReadHolder<Observe> {
    /// Both exchange families' newest liquidity clocks, read inside the shared
    /// cut.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails.
    pub fn exchange_clocks(&self, chain_id: i64) -> Result<ExchangeClocks, ReadError> {
        self.inner.exchange_clocks(chain_id)
    }

    /// The full three-state family anchor for `chain_id` + `family`, read inside
    /// the shared cut.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails.
    pub fn family_anchor(
        &self,
        chain_id: i64,
        family: ExchangeFamily,
    ) -> Result<FamilyAnchor, ReadError> {
        Ok(self.inner.exchange_clocks(chain_id)?.anchor(family))
    }

    /// One pool's coherent liquidity state, read inside the shared cut for the
    /// expected chain bound at open (or a unique chain for an unbound cut).
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails or a stored column does not decode.
    pub fn pool_snapshot(&self, pool: &PoolRef) -> Result<Option<PoolSnapshot>, ReadError> {
        self.inner.pool_snapshot(pool)
    }

    /// One pool's coherent liquidity state for an explicit chain; a cut bound
    /// to a different chain refuses (`None`).
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails or a stored column does not decode.
    pub fn pool_snapshot_for_chain(
        &self,
        chain_id: i64,
        pool: &PoolRef,
    ) -> Result<Option<PoolSnapshot>, ReadError> {
        self.inner.pool_snapshot_for_chain(chain_id, pool)
    }

    /// One chain's coherent token catalog, read inside the shared cut.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails or a stored column does not decode.
    pub fn token_catalog(&self, chain_id: i64) -> Result<TokenCatalog, ReadError> {
        self.inner.token_catalog(chain_id)
    }

    /// One chain's coherent path graph, read inside the shared cut.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails, a stored column does not decode, or
    /// a `pools.kind` is outside the vocabulary the graph can represent.
    pub fn path_graph(
        &self,
        chain_id: i64,
        pool_kinds: &[crate::PoolKind],
        min_degree: u32,
    ) -> Result<PathGraph, ReadError> {
        self.inner.path_graph(chain_id, pool_kinds, min_degree)
    }

    /// The exact status of every requested pool-exchange scope, read inside the
    /// shared cut against `observation`.
    ///
    /// # Errors
    ///
    /// [`ReadError::Scope`] when a scope is foreign to this database, is not a
    /// pool exchange, or sits on another chain, and [`ReadError::Sync`] when a
    /// registry read or fence probe fails.
    pub fn exchange_statuses(
        &self,
        scopes: &[ProjectionId],
        observation: Observation,
    ) -> Result<ExchangeStatuses, ReadError> {
        self.inner.exchange_statuses(scopes, observation, now_ms())
    }

    /// One chain's construction input, read inside the shared cut.
    ///
    /// # Errors
    ///
    /// Same conditions as [`HeldRead::pool_construction_input`].
    pub fn pool_construction_input(
        &self,
        chain_id: i64,
        exchange_scopes: &[ProjectionId],
        observation: Observation,
    ) -> Result<PoolConstructionInput, ReadError> {
        self.inner
            .pool_construction_input(chain_id, exchange_scopes, observation, now_ms())
    }
}

/// A connection to `path` with the open PRAGMAs applied, the schema gate run
/// (never healing), `query_only=on` set, and one deferred read transaction
/// begun — the open every held read starts from.
///
/// # Errors
///
/// [`DbError::Sqlite`] on a connection/PRAGMA/DDL failure and
/// [`DbError::UnrecognizedSchema`] for an unrecognized file.
pub(crate) fn open_held_connection(path: &Path) -> Result<(Connection, SchemaState), DbError> {
    let (conn, state) = ensure_schema_at_open(path, false, primed_connection)?;
    conn.pragma_update(None, "query_only", "on")?;
    // `query_only=on` blocks INSERT/UPDATE/DELETE but NOT transaction control
    // (BEGIN/COMMIT) — verified by `tests/wal_snapshot_isolation.rs`. The
    // snapshot is established at the first SELECT inside (deferred behavior).
    conn.execute_batch("BEGIN;")?;
    match state {
        SchemaState::Unrecognized => Err(DbError::UnrecognizedSchema),
        other => Ok((conn, other)),
    }
}

/// A raw connection to `path` (`:memory:` supported) with the three
/// concurrency PRAGMAs already applied — the connection factory
/// [`ensure_schema_at_open`] takes, used for the initial open.
///
/// # Errors
///
/// [`DbError::Sqlite`] on a connection or PRAGMA failure.
fn primed_connection(path: &Path) -> Result<Connection, DbError> {
    let conn = if path == Path::new(":memory:") {
        Connection::open_in_memory()?
    } else {
        Connection::open(path)?
    };
    // The shared helper retries the fresh-file WAL switch, which SQLite's busy
    // handler does NOT cover.
    apply_open_pragmas(&conn)?;
    Ok(conn)
}

#[cfg(test)]
mod tests;
