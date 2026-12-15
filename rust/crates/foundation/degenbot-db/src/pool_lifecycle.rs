//! The pool exchange-lifecycle capability: one private write connection, the
//! database's EXCLUSIVE maintenance hold, and the ONE operation a pool
//! exchange's lifecycle owns — reset.
//!
//! A pool projection's substrate is the exchange row itself: the
//! `(chain_id, name, factory, deployer)` identity a run fetches `PoolCreated` events
//! from, the V4 `pool_managers` row it reads pool ids through, and its
//! per-pool `pool_sync_cursors` rows (the coordinator's liquidity progress
//! truth); legacy `(last_update_block, cursor_origin)` columns are reset as
//! cold-boot metadata only and never seed or resume the coordinator. A reset is those same facts over a purged exchange — structurally
//! identical to a freshly activated one — which is why the purge and the
//! activation seed are composed inside ONE transaction here instead of in a
//! caller.
//!
//! # One exchange, never every exchange
//!
//! Every door in this module takes exactly one `exchanges.id`, and the
//! capability has no batch form: a reset's blast radius is one pool projection,
//! and the surface cannot state a wider one (ADR-111 D15, Q26).
//!
//! # Why this is exclusive maintenance
//!
//! The purge deletes the pool rows an active run is applying to, and the re-seed
//! completes the very row a run reads its cursor from. This capability therefore
//! takes the EXCLUSIVE maintenance hold ([`MaintenanceGuard`]) for its lifetime:
//! every durable participant — a run's projection writer guard, a held read, a
//! read session, a metadata write, a backup — takes the shared hold of the same
//! fence, so the exclusive hold already excludes them all and is refused while
//! they hold.
//!
//! The hold is taken BEFORE the write connection is opened, so a database a
//! maintenance operation is reshaping is never opened for a write, and both live
//! inside the capability. No `rusqlite` transaction or connection guard outlives a
//! call: each operation's transaction opens and commits inside one synchronous
//! frame.
//!
//! # What this capability is not
//!
//! It is not a run: a reset moves no chunk, writes no cursor advance, and
//! records no lifecycle, so the exclusive hold alone authorizes it. It is not a
//! cold-boot bootstrap either — the pool upserts a run writes stay inside the
//! backfill writer's own transaction — and it reads no chain: the seed's identity
//! is the exchange row the caller already stored or a registry's own fact, so
//! `degenbot-db` needs no RPC dependency (ADR-005).
//!
//! # The private connection
//!
//! The connection never escapes and no general write door exists on the type:
//!
//! ```compile_fail
//! use degenbot_db::pool_lifecycle::PoolLifecycleWriter;
//!
//! fn raw(writer: &PoolLifecycleWriter) {
//!     let _connection = writer.connection();
//! }
//! ```
//!
//! ```compile_fail
//! use degenbot_db::pool_lifecycle::PoolLifecycleWriter;
//!
//! fn lock(writer: &PoolLifecycleWriter) {
//!     let _guard = writer.lock();
//! }
//! ```
//!
//! ```compile_fail
//! use degenbot_db::pool_lifecycle::PoolLifecycleWriter;
//!
//! fn general(writer: &PoolLifecycleWriter) {
//!     writer.execute("DELETE FROM exchanges", []);
//! }
//! ```

use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::exchange_config::ExchangeActivationSeed;
use crate::maintenance::MaintenanceGuard;
use crate::ops::canonical_database_path;
use crate::rows::ExchangeRow;
use crate::sync::lifecycle::CursorOrigin;
use crate::sync::{
    Acknowledge, DeclaredClear, ProjectionId, RunRecord, RunRegistry, SyncError,
    TerminalDisposition,
};
use crate::write::PoolExchangePurgeCount;

/// The stored cursor triple a reset verifies by reading it back.
const EXCHANGE_RESET_FACTS: &str =
    "SELECT active, last_update_block, cursor_origin FROM exchanges WHERE id = ?1";

/// The V4 anchor rows a reset must leave behind: the managers a cold boot reads
/// pool ids through.
const EXCHANGE_MANAGER_ROWS: &str = "SELECT COUNT(*) FROM pool_managers WHERE exchange_id = ?1";

/// The facts a pool reset verifies by reading the transaction it just wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolExchangeResetFacts {
    /// The exchange row's `active` flag after the reset — read from the row,
    /// not assumed.
    pub exchange_activated: bool,
    /// The `pool_managers` rows the exchange holds after the reset: the V4
    /// cold boot's fetch anchor reads pool ids through them.
    pub managers_retained: i64,
    /// The cursor origin the reset left — the bootstrap claim, read back.
    pub cursor_origin: CursorOrigin,
    /// The numeric marker the reset left: absent, because a cold boot claims no
    /// position.
    pub last_update_block: Option<u64>,
}

/// The record clear a pool reset states for the exchange it rewinds.
///
/// `StopReason::ResetRequired` declares one administrative clear, and this
/// command is that clear for a pool exchange: a reset acknowledges the
/// exchange's own run record in the transaction that purges it.
/// `expected_version` is the version the caller read under this capability's
/// maintenance hold, so the transaction refuses a record that moved since, and
/// the purge rolls back with the refusal.
#[derive(Clone, Copy, Debug)]
pub struct PoolResetClear<'a> {
    /// The scope whose record the reset clears.
    pub projection: &'a ProjectionId,
    /// The `record_version` the caller read under this capability's hold, or
    /// `None` when it read no record.
    pub expected_version: Option<i64>,
    /// Why the reset clears the record.
    pub reason: &'a str,
    /// When the reset runs.
    pub now_ms: i64,
}

/// What one reset did about the record its projection carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolResetClearOutcome {
    /// The record declared this reset as its clear, and the transaction
    /// acknowledged the version the clear produced.
    Acknowledged {
        /// The `record_version` the acknowledgement pins.
        record_version: i64,
    },
    /// The projection carries no run record, so there is nothing to clear.
    NoRecord,
    /// The record is not blocked on an intervention, so no clear is owed.
    NotBlocked {
        /// The disposition the record carries.
        disposition: TerminalDisposition,
    },
    /// The record is blocked on another administrative clear, which a reset
    /// never writes.
    OtherClear {
        /// The clear the record declares.
        declared: DeclaredClear,
    },
    /// The record stores a mode no run this binary admits, so the reset
    /// acknowledged it: a dead record's declared clear is not consulted, and a
    /// record left unacknowledged would refuse every run after the reset.
    HistoricalCleared {
        /// The `record_version` the acknowledgement pins.
        record_version: i64,
    },
}

/// Why a reset refused to commit.
#[derive(Debug, thiserror::Error)]
pub enum PoolResetError {
    /// The database's own refusal.
    #[error(transparent)]
    Database(#[from] DbError),
    /// The record the reset would clear moved under it.
    #[error(transparent)]
    Coordination(#[from] SyncError),
}

/// What one exchange reset removed, the facts it read back from the same
/// transaction, and what it did about the exchange's run record.
#[derive(Clone, Debug)]
pub struct PoolExchangeReset {
    /// The per-relation row counts the purge removed.
    pub removed: Vec<PoolExchangePurgeCount>,
    /// The cold-boot substrate the same transaction left behind.
    pub facts: PoolExchangeResetFacts,
    /// The acknowledgement the same transaction wrote, when one was owed.
    pub clear: PoolResetClearOutcome,
}

/// One exchange's purge plan: the row the id named and the per-relation counts a
/// purge of it would remove, read in one snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolExchangePurgePlan {
    exchange: ExchangeRow,
    counts: Vec<PoolExchangePurgeCount>,
}

impl PoolExchangePurgePlan {
    /// The exchange row the plan purges.
    #[must_use]
    pub const fn exchange(&self) -> &ExchangeRow {
        &self.exchange
    }

    /// The per-relation counts, in purge order.
    #[must_use]
    pub fn counts(&self) -> &[PoolExchangePurgeCount] {
        &self.counts
    }
}

/// The exchange-lifecycle capability: one write connection plus the database's
/// exclusive maintenance hold for its whole lifetime.
///
/// See this module's documentation for what it deliberately has no access to;
/// the type is the boundary, not a convention.
pub struct PoolLifecycleWriter {
    connection: Mutex<Connection>,
    database: PathBuf,
    maintenance: MaintenanceGuard,
}

impl PoolLifecycleWriter {
    /// Open the lifecycle capability over `path`.
    ///
    /// The exclusive maintenance hold is taken BEFORE the connection is opened,
    /// and it lives exactly as long as the capability does. An in-memory database
    /// has no file to fence, so it takes the in-memory hold — the same shape
    /// [`AaveLifecycleWriter::open`][crate::aave_lifecycle::AaveLifecycleWriter::open]
    /// uses.
    ///
    /// # Errors
    ///
    /// [`DbError::MaintenanceHeld`] when another participant or maintenance
    /// operation holds the fence, [`DbError::Io`] when the fence or the file
    /// cannot be opened, [`DbError::Sqlite`] on a PRAGMA/DDL failure, and
    /// [`DbError::UnrecognizedSchema`] / [`DbError::MigrationRequired`] /
    /// [`DbError::SchemaAhead`] for a file this binary will not write.
    pub fn open(path: &Path) -> Result<Self, DbError> {
        let maintenance = MaintenanceGuard::acquire(path)?;
        let database = if maintenance.database() == Path::new(MaintenanceGuard::IN_MEMORY) {
            PathBuf::from(MaintenanceGuard::IN_MEMORY)
        } else {
            canonical_database_path(maintenance.database())?
        };
        let (connection, _state) = DegenbotDb::open_metadata_connection(path)?;
        Ok(Self {
            connection: Mutex::new(connection),
            database,
            maintenance,
        })
    }

    /// The canonical database this capability writes: a write through it reaches
    /// that file and no other.
    #[must_use]
    pub fn database(&self) -> &Path {
        &self.database
    }

    /// The exchange row `exchange_id` names, read before any write: a reset
    /// resolves its target here, so an unknown id costs no write and no purge
    /// plan.
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] when no exchange row matches `exchange_id`, or
    /// [`DbError::Sqlite`] on a query failure.
    pub fn exchange_target(&self, exchange_id: i64) -> Result<ExchangeRow, DbError> {
        let connection = self.connection.lock();
        DegenbotDb::fetch_exchange_on_conn(&connection, exchange_id)?.ok_or_else(|| {
            DbError::MissingRow(format!("exchanges id={exchange_id} (lifecycle target)"))
        })
    }

    /// The purge plan for `exchange_id`: the row it names and the per-relation
    /// counts a reset would remove. Reads only — the `--dry-run` preview, read
    /// under this capability's exclusive hold so the plan cannot straddle a
    /// writer.
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] when no exchange row matches `exchange_id`, or
    /// [`DbError::Sqlite`] on a query failure.
    pub fn plan(&self, exchange_id: i64) -> Result<PoolExchangePurgePlan, DbError> {
        let mut connection = self.connection.lock();
        let transaction = connection.transaction()?;
        let exchange =
            DegenbotDb::fetch_exchange_on_conn(&transaction, exchange_id)?.ok_or_else(|| {
                DbError::MissingRow(format!("exchanges id={exchange_id} (purge plan)"))
            })?;
        let counts = DegenbotDb::count_pool_exchange_rows_on_conn(&transaction, exchange_id)?;
        transaction.rollback()?;
        Ok(PoolExchangePurgePlan { exchange, counts })
    }

    /// Purge `exchange_id`, re-seed its cold-boot substrate from the exchange
    /// row, and acknowledge the run record the reset's own clear names — ONE
    /// transaction, the same composition as [`Self::reset`], with the seed read
    /// from the row this capability already targets.
    ///
    /// This is the operator door: nothing about a pool exchange's substrate is a
    /// chain read, so the row's stored `(chain_id, name, factory, deployer)` IS
    /// the seed. [`Self::reset`] takes a caller's seed instead, for a caller
    /// that states an identity from its own registry (a V4 manager to
    /// re-register, a deployment the row has not caught up with yet).
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::reset`], plus [`DbError::MissingRow`] when the
    /// id names no exchange row.
    pub fn reset_exchange(
        &self,
        exchange_id: i64,
        reason: &str,
        now_ms: i64,
    ) -> Result<PoolExchangeReset, PoolResetError> {
        let exchange = self.exchange_target(exchange_id)?;
        let seed = ExchangeActivationSeed {
            chain_id: exchange.chain_id,
            name: &exchange.name,
            factory: exchange.factory,
            deployer: exchange.deployer,
            pool_manager: None,
        };
        let projection =
            ProjectionId::pool_exchange(&self.database, exchange.chain_id, exchange_id)?;
        let observed = self.record(&projection)?;
        let clear = PoolResetClear {
            projection: &projection,
            expected_version: observed.map(|record| record.record_version),
            reason,
            now_ms,
        };
        self.reset(exchange_id, &seed, &clear)
    }

    /// The run record `projection` carries, read under this capability's
    /// maintenance hold: the version a reset states, so the acknowledgement it
    /// writes is pinned to a version read under the same hold that authorizes the
    /// write.
    ///
    /// # Errors
    ///
    /// [`SyncError::DatabaseMismatch`] when `projection` belongs to another
    /// database, or [`SyncError::Db`] on a query failure.
    pub fn record(&self, projection: &ProjectionId) -> Result<Option<RunRecord>, SyncError> {
        let connection = self.connection.lock();
        RunRegistry::new(&self.database)?.load_record_on(&connection, projection)
    }

    /// Purge `exchange_id`, re-seed its cold-boot substrate from `seed`, and
    /// acknowledge the run record `clear` names — all in ONE transaction —
    /// returning the counts the purge removed, the facts that transaction left
    /// behind, and the clear it wrote.
    ///
    /// The re-seed keys the exchange by `(chain_id, name)`, so a seed that names
    /// another row is refused rather than reported as a half-reset — and the
    /// refusal rolls the purge back with it. The acknowledgement is the same
    /// guarantee for the record: a record that moved since `clear`'s caller read
    /// it refuses the clear, and the purge rolls back with the refusal.
    ///
    /// The cursor is rewound before the exchange is activated, so the activation
    /// state machine sees a cold-boot claim: a reset is the resolution of the
    /// ambiguous stored progress that machine refuses, never an activation of it.
    ///
    /// A record that owes no clear — none exists, its disposition is not
    /// `InterventionRequired`, or it declares another administrative clear —
    /// writes nothing and is reported as such.
    ///
    /// # Errors
    ///
    /// [`PoolResetError::Database`] with [`DbError::MissingRow`] when no exchange
    /// row matches `exchange_id`, [`DbError::Decode`] when the seed names another
    /// row or the reset's own read-back does not decode, and [`DbError::Sqlite`]
    /// on a statement failure; [`PoolResetError::Coordination`] when the
    /// projection belongs to another database or the record moved under the
    /// reset. Every arm leaves the database byte-identical.
    pub fn reset(
        &self,
        exchange_id: i64,
        seed: &ExchangeActivationSeed<'_>,
        clear: &PoolResetClear<'_>,
    ) -> Result<PoolExchangeReset, PoolResetError> {
        let registry = RunRegistry::new(&self.database)?;
        let mut connection = self.connection.lock();
        let transaction = connection.transaction().map_err(DbError::from)?;
        let removed = DegenbotDb::count_pool_exchange_rows_on_conn(&transaction, exchange_id)?;
        let facts = purge_and_reseed(&transaction, exchange_id, seed)?;
        let cleared = clear_record(&registry, &transaction, &self.maintenance, clear)?;
        transaction.commit().map_err(DbError::from)?;
        Ok(PoolExchangeReset {
            removed,
            facts,
            clear: cleared,
        })
    }
}

/// Purge `exchange_id`, rewind its cursor, re-seed its identity, activate it,
/// and read the facts back — all on the caller's transaction.
fn purge_and_reseed(
    conn: &Connection,
    exchange_id: i64,
    seed: &ExchangeActivationSeed<'_>,
) -> Result<PoolExchangeResetFacts, DbError> {
    DegenbotDb::reset_pool_exchange_on_conn(conn, exchange_id)?;

    let (reseeded_id, _created) = seed_exchange(conn, seed)?;
    if reseeded_id != exchange_id {
        return Err(DbError::Decode(format!(
            "reset of exchange {exchange_id} re-seeded id {reseeded_id}: the name {} names another row",
            seed.name
        )));
    }
    DegenbotDb::set_exchange_active_on_conn(conn, exchange_id, true)?;

    read_reset_facts(conn, exchange_id)
}

/// Seed (or complete) the exchange `seed` states, reporting the row it
/// resolved and whether that write created it.
///
/// An existing row keeps its identity: the get-or-create returns it unchanged,
/// so a reset never re-states a factory or deployer the database already holds.
fn seed_exchange(
    conn: &Connection,
    seed: &ExchangeActivationSeed<'_>,
) -> Result<(i64, bool), DbError> {
    let known = DegenbotDb::fetch_exchange_by_name_on_conn(conn, seed.chain_id, seed.name)?;
    let row = DegenbotDb::upsert_exchange_on_conn(
        conn,
        seed.chain_id,
        seed.name,
        seed.factory,
        seed.deployer,
    )?;
    if let Some(manager) = seed.pool_manager {
        DegenbotDb::upsert_pool_manager_on_conn(
            conn,
            manager.address,
            seed.chain_id,
            seed.name,
            Some(manager.state_view),
            row.id,
        )?;
    }
    Ok((row.id, known.is_none()))
}

/// Acknowledge the record `clear` names on the caller's transaction, or state
/// why no acknowledgement is owed.
fn clear_record(
    registry: &RunRegistry,
    conn: &Connection,
    maintenance: &MaintenanceGuard,
    clear: &PoolResetClear<'_>,
) -> Result<PoolResetClearOutcome, SyncError> {
    let Some(record) = registry.load_record_on(conn, clear.projection)? else {
        return match clear.expected_version {
            None => Ok(PoolResetClearOutcome::NoRecord),
            Some(expected_version) => Err(SyncError::RecordChanged {
                projection: clear.projection.key(),
                expected_version: Some(expected_version),
                current_version: None,
            }),
        };
    };
    if clear.expected_version != Some(record.record_version) {
        return Err(SyncError::RecordChanged {
            projection: clear.projection.key(),
            expected_version: clear.expected_version,
            current_version: Some(record.record_version),
        });
    }
    if record.refused_run_mode().is_some() {
        let cleared = registry.acknowledge_in(
            conn,
            maintenance,
            clear.projection,
            Acknowledge {
                expected_version: record.record_version,
                reason: clear.reason.to_string(),
                declared: DeclaredClear::PoolReset,
                now_ms: clear.now_ms,
            },
        )?;
        return Ok(PoolResetClearOutcome::HistoricalCleared {
            record_version: cleared.record_version,
        });
    }
    if record.disposition != TerminalDisposition::InterventionRequired {
        return Ok(PoolResetClearOutcome::NotBlocked {
            disposition: record.disposition,
        });
    }
    let declared = record.declared_clear()?;
    if declared != DeclaredClear::PoolReset {
        return Ok(PoolResetClearOutcome::OtherClear { declared });
    }
    let cleared = registry.acknowledge_in(
        conn,
        maintenance,
        clear.projection,
        Acknowledge {
            expected_version: record.record_version,
            reason: clear.reason.to_string(),
            declared,
            now_ms: clear.now_ms,
        },
    )?;
    Ok(PoolResetClearOutcome::Acknowledged {
        record_version: cleared.record_version,
    })
}

/// Read the reset facts from the transaction the reset wrote.
fn read_reset_facts(
    conn: &Connection,
    exchange_id: i64,
) -> Result<PoolExchangeResetFacts, DbError> {
    let stored: Option<(bool, Option<i64>, Option<String>)> = conn
        .query_row(EXCHANGE_RESET_FACTS, params![exchange_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    let (exchange_activated, stamp, origin) = stored.ok_or_else(|| {
        DbError::MissingRow(format!("exchanges id={exchange_id} (reset verification)"))
    })?;

    let origin = origin.ok_or_else(|| {
        DbError::Decode(format!(
            "exchanges id={exchange_id} carries no cursor_origin after its reset"
        ))
    })?;
    let cursor_origin = CursorOrigin::parse(&origin).map_err(|_| {
        DbError::Decode(format!("exchanges id={exchange_id} cursor_origin {origin}"))
    })?;
    let last_update_block = match stamp {
        Some(value) => Some(u64::try_from(value).map_err(|_| {
            DbError::Decode(format!(
                "exchanges id={exchange_id} last_update_block {value} is negative"
            ))
        })?),
        None => None,
    };
    let managers_retained: i64 =
        conn.query_row(EXCHANGE_MANAGER_ROWS, params![exchange_id], |row| {
            row.get(0)
        })?;

    Ok(PoolExchangeResetFacts {
        exchange_activated,
        managers_retained,
        cursor_origin,
        last_update_block,
    })
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use std::path::{Path, PathBuf};

    use alloy::primitives::{address, Address, B256};
    use rusqlite::types::ValueRef;
    use rusqlite::Connection;
    use tempfile::TempDir;

    use super::*;
    use crate::exchange_config::{ExchangeConfigWriter, PoolManagerRegistration};
    use crate::maintenance::ParticipantGuard;
    use crate::pool_updater::PoolUpdaterDb;
    use crate::sync::pool_sync::{ScanFrontier, ScanFrontierAdvance, ScanFrontierOrigin};
    use crate::sync::{
        BlockCoordinate, Mode, ProjectionWriterGuard, RecordedMode, RunOutcome, RunStart,
        StopReason,
    };

    const CHAIN: i64 = 1;
    const V3_NAME: &str = "uniswap_v3";
    const V4_NAME: &str = "uniswap_v4";
    const V3_FACTORY: Address = address!("0x1F98431c8aD98523631AE4a59f267346ea31F984");
    const V4_MANAGER: Address = address!("0x00000000000444F6DC9C6A6Fc78Fa31c6a7C8e1d");
    const V4_STATE_VIEW: Address = address!("0x49aab6879414105c7D7C09d2Cb01414e2e9dE828");
    const TOKEN_0: i64 = 1;
    const TOKEN_1: i64 = 2;
    const WARM: i64 = 21_000_000;
    const POOL_HASH: &str = "0x21c67e77068de97969ba93d4aab21826d33ca12bb9f565d8496e8fda8a82ca27";

    fn database(dir: &Path) -> PathBuf {
        let path = dir.join("degenbot.db");
        crate::ops::create_new_database(&path).unwrap();
        path
    }

    /// One activated exchange, created through the configuration capability so
    /// the row's identity is the one a real registration writes.
    fn activate(
        path: &Path,
        name: &str,
        factory: Address,
        pool_manager: Option<PoolManagerRegistration>,
    ) -> i64 {
        ExchangeConfigWriter::open(path)
            .unwrap()
            .activate(&ExchangeActivationSeed {
                chain_id: CHAIN,
                name,
                factory,
                deployer: None,
                pool_manager,
            })
            .unwrap()
            .exchange_id
    }

    fn seed(name: &str) -> ExchangeActivationSeed<'_> {
        ExchangeActivationSeed {
            chain_id: CHAIN,
            name,
            factory: V3_FACTORY,
            deployer: None,
            pool_manager: None,
        }
    }

    fn clear_request(
        path: &Path,
        exchange_id: i64,
        expected_version: Option<i64>,
    ) -> PoolResetClear<'static> {
        let projection = Box::leak(Box::new(
            ProjectionId::pool_exchange(path, CHAIN, exchange_id).unwrap(),
        ));
        PoolResetClear {
            projection,
            expected_version,
            reason: "pool reset",
            now_ms: 4_000,
        }
    }

    fn connection(path: &Path) -> Connection {
        Connection::open(path).unwrap()
    }

    /// One relation's rows, rendered so two reads of one row are one string.
    fn rows(path: &Path, sql: &str, params: impl rusqlite::Params) -> Vec<String> {
        let conn = connection(path);
        let mut statement = conn.prepare(sql).unwrap();
        let mut rows = statement.query(params).unwrap();
        let mut rendered = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            let mut fields = Vec::new();
            for index in 0..row.as_ref().column_count() {
                let value = row.get_ref(index).unwrap();
                fields.push(match value {
                    ValueRef::Null => "NULL".to_string(),
                    ValueRef::Integer(value) => value.to_string(),
                    ValueRef::Real(value) => value.to_string(),
                    ValueRef::Text(value) => String::from_utf8_lossy(value).to_string(),
                    ValueRef::Blob(value) => format!("x{}", value.len()),
                });
            }
            rendered.push(fields.join("|"));
        }
        rendered
    }

    /// Every table in the database, with every row, as one ordered dump: the
    /// whole file a refusal must leave untouched.
    fn whole_database(path: &Path) -> Vec<(String, Vec<String>)> {
        let conn = connection(path);
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        tables
            .into_iter()
            .map(|table| {
                let dump = rows(path, &format!("SELECT * FROM {table}"), []);
                (table, dump)
            })
            .collect()
    }

    /// The rows ONE exchange's projection owns, read through that exchange's own
    /// keys: the state a reset of another exchange must leave byte-identical.
    fn projection_of(path: &Path, exchange_id: i64) -> Vec<(String, Vec<String>)> {
        let pool_child = "SELECT * FROM {table} WHERE pool_id IN \
                          (SELECT id FROM pools WHERE exchange_id = ?1) ORDER BY rowid";
        let managed_child = "SELECT * FROM {table} WHERE managed_pool_id IN \
                             (SELECT mp.id FROM managed_pools mp \
                              JOIN pool_managers pm ON pm.id = mp.manager_id \
                              WHERE pm.exchange_id = ?1) ORDER BY rowid";
        let mut dump = vec![
            (
                "pools".to_string(),
                rows(
                    path,
                    "SELECT * FROM pools WHERE exchange_id = ?1 ORDER BY rowid",
                    params![exchange_id],
                ),
            ),
            (
                "liquidity_positions".to_string(),
                rows(
                    path,
                    &pool_child.replace("{table}", "liquidity_positions"),
                    params![exchange_id],
                ),
            ),
            (
                "managed_pools".to_string(),
                rows(
                    path,
                    "SELECT * FROM managed_pools WHERE manager_id IN \
                     (SELECT id FROM pool_managers WHERE exchange_id = ?1) ORDER BY rowid",
                    params![exchange_id],
                ),
            ),
            (
                "uniswap_v4_pools".to_string(),
                rows(
                    path,
                    &managed_child.replace("{table}", "uniswap_v4_pools"),
                    params![exchange_id],
                ),
            ),
            (
                "managed_pool_liquidity_positions".to_string(),
                rows(
                    path,
                    &managed_child.replace("{table}", "managed_pool_liquidity_positions"),
                    params![exchange_id],
                ),
            ),
            (
                "pool_managers".to_string(),
                rows(
                    path,
                    "SELECT * FROM pool_managers WHERE exchange_id = ?1 ORDER BY rowid",
                    params![exchange_id],
                ),
            ),
            (
                "exchanges".to_string(),
                rows(
                    path,
                    "SELECT * FROM exchanges WHERE id = ?1",
                    params![exchange_id],
                ),
            ),
        ];
        for table in crate::schema::table::V2_V3_SUBCLASS_TABLES {
            dump.push((
                (*table).to_string(),
                rows(
                    path,
                    &pool_child.replace("{table}", table),
                    params![exchange_id],
                ),
            ));
        }
        for table in [
            "pool_exchange_continuous_deltas",
            "pool_exchange_continuous_frames",
            "pool_exchange_continuous_checkpoints",
            "exchange_scan_frontiers",
            "pool_sync_cursors",
            "pool_sync_event_receipts",
        ] {
            dump.push((
                table.to_string(),
                rows(
                    path,
                    &format!("SELECT * FROM {table} WHERE exchange_id = ?1 ORDER BY rowid"),
                    params![exchange_id],
                ),
            ));
        }
        dump.push((
            "erc20_tokens".to_string(),
            rows(path, "SELECT * FROM erc20_tokens ORDER BY rowid", []),
        ));
        dump
    }

    /// Two tokens, one V3 pool with its tick map and continuous evidence for
    /// `exchange_id`, committed at `WARM`.
    fn populate_v3(path: &Path, exchange_id: i64, pool: &str) {
        let conn = connection(path);
        insert_tokens(&conn);
        conn.execute(
            "INSERT INTO pools (address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![pool, CHAIN, V3_NAME, TOKEN_0, TOKEN_1, exchange_id],
        )
        .unwrap();
        let pool_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO uniswap_v3_pools \
             (pool_id, tick_spacing, liquidity_update_block, liquidity_update_log_index, \
              fee_token0, fee_token1, fee_denominator) \
             VALUES (?1, 60, ?2, 0, 500, 500, 1_000_000)",
            params![pool_id, WARM],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO liquidity_positions (pool_id, tick, liquidity_net, liquidity_gross) \
             VALUES (?1, 100, '1', '1')",
            params![pool_id],
        )
        .unwrap();
        populate_evidence(&conn, exchange_id);
        commit_cursor(&conn, exchange_id, "pool", pool_id, WARM);
    }

    /// One V4 managed pool with its tick map for `exchange_id`'s manager.
    fn populate_v4(path: &Path, exchange_id: i64) {
        let conn = connection(path);
        insert_tokens(&conn);
        let manager_id: i64 = conn
            .query_row(
                "SELECT id FROM pool_managers WHERE exchange_id = ?1",
                params![exchange_id],
                |row| row.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO managed_pools (kind, manager_id) VALUES (?1, ?2)",
            params![V4_NAME, manager_id],
        )
        .unwrap();
        let managed_pool_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO uniswap_v4_pools \
             (managed_pool_id, pool_hash, hooks, currency0_id, currency1_id, fee_currency0, \
              fee_currency1, fee_denominator, tick_spacing, liquidity_update_block, \
              liquidity_update_log_index) \
             VALUES (?1, ?2, ?3, ?4, ?5, 500, 500, 1_000_000, 60, ?6, 0)",
            params![
                managed_pool_id,
                POOL_HASH,
                "0x0000000000000000000000000000000000000000",
                TOKEN_0,
                TOKEN_1,
                WARM
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO managed_pool_liquidity_positions \
             (managed_pool_id, tick, liquidity_net, liquidity_gross) \
             VALUES (?1, 100, '1', '1')",
            params![managed_pool_id],
        )
        .unwrap();
        populate_evidence(&conn, exchange_id);
        commit_cursor(&conn, exchange_id, "managed_pool", managed_pool_id, WARM);
    }

    fn insert_tokens(conn: &Connection) {
        conn.execute(
            "INSERT OR IGNORE INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (?1, ?2, ?3, 'Token', 'TOK', 18)",
            params![TOKEN_0, CHAIN, "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"],
        )
        .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (?1, ?2, ?3, 'Token', 'TOK', 6)",
            params![TOKEN_1, CHAIN, "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"],
        )
        .unwrap();
    }

    /// One committed block frame, its delta, and one checkpoint: the exchange's
    /// continuous evidence.
    fn populate_evidence(conn: &Connection, exchange_id: i64) {
        conn.execute(
            "INSERT INTO pool_exchange_continuous_frames \
             (exchange_id, chain_id, block_number, block_hash, parent_block_hash) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                exchange_id,
                CHAIN,
                WARM,
                POOL_HASH,
                "0x0000000000000000000000000000000000000000000000000000000000000001"
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_exchange_continuous_deltas \
             (exchange_id, frame_hash, delta_sequence, encoding_version, delta_encoding) \
             VALUES (?1, ?2, 0, 'v1', '[]')",
            params![exchange_id, POOL_HASH],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_exchange_continuous_checkpoints \
             (exchange_id, block_number, block_hash, encoding_version, checkpoint_payload) \
             VALUES (?1, ?2, ?3, 'v1', '{}')",
            params![exchange_id, WARM, POOL_HASH],
        )
        .unwrap();
    }

    fn commit_cursor(
        conn: &Connection,
        exchange_id: i64,
        subject_kind: &str,
        subject_id: i64,
        height: i64,
    ) {
        conn.execute(
            "UPDATE exchanges SET last_update_block = ?2, cursor_origin = 'forward' \
             WHERE id = ?1",
            params![exchange_id, height],
        )
        .unwrap();
        let hash = format!("0x{}", "11".repeat(32));
        conn.execute(
            "INSERT INTO pool_sync_cursors \
             (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
              synced_through_block, synced_through_hash) \
             VALUES (?1, ?2, ?3, 'ready', ?4, ?5, ?4, ?5)",
            params![subject_kind, subject_id, exchange_id, height, hash],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_sync_event_receipts \
             (exchange_id, subject_kind, subject_id, block_number, log_index) \
             VALUES (?1, ?2, ?3, ?4, 0)",
            params![exchange_id, subject_kind, subject_id, height],
        )
        .unwrap();
    }

    /// The exchange's stored cursor triple, as a fresh read sees it.
    fn stored_cursor(
        path: &Path,
        exchange_id: i64,
    ) -> (bool, Option<i64>, Option<String>, Option<String>) {
        connection(path)
            .query_row(
                "SELECT active, last_update_block, cursor_origin, last_update_block_hash \
                 FROM exchanges WHERE id = ?1",
                params![exchange_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap()
    }

    fn row_count(path: &Path, sql: &str, params: impl rusqlite::Params) -> i64 {
        connection(path)
            .query_row(sql, params, |row| row.get(0))
            .unwrap()
    }

    /// A V3 exchange and a V4 exchange on one chain, both populated and both
    /// carrying a committed Forward cursor.
    fn two_exchange_database(dir: &Path) -> (PathBuf, i64, i64) {
        let path = database(dir);
        let v3 = activate(&path, V3_NAME, V3_FACTORY, None);
        populate_v3(&path, v3, "0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640");
        let v4 = activate(
            &path,
            V4_NAME,
            address!("0x0000000000000000000000000000000000000001"),
            Some(PoolManagerRegistration {
                address: V4_MANAGER,
                state_view: V4_STATE_VIEW,
            }),
        );
        populate_v4(&path, v4);
        (path, v3, v4)
    }

    #[test]
    fn the_capability_and_every_participant_exclude_each_other() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());

        let participant = ParticipantGuard::acquire(&path).unwrap();
        assert!(
            matches!(
                PoolLifecycleWriter::open(&path),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "a live participant refuses the capability"
        );
        drop(participant);

        let maintenance = MaintenanceGuard::acquire(&path).unwrap();
        assert!(
            matches!(
                PoolLifecycleWriter::open(&path),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "a maintenance operation refuses the capability"
        );
        drop(maintenance);

        let writer = PoolLifecycleWriter::open(&path).unwrap();
        assert_eq!(writer.database(), std::fs::canonicalize(&path).unwrap());
        assert!(
            matches!(
                ParticipantGuard::acquire(&path),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "the capability's exclusive hold refuses every participant"
        );
        drop(writer);
        drop(ParticipantGuard::acquire(&path).unwrap());
    }

    #[test]
    fn the_exchange_target_is_a_typed_refusal_for_an_unknown_id() {
        let dir = TempDir::new().unwrap();
        let (path, v3, _v4) = two_exchange_database(dir.path());

        let writer = PoolLifecycleWriter::open(&path).unwrap();
        let target = writer.exchange_target(v3).unwrap();
        assert_eq!(
            (target.id, target.chain_id, target.name.as_str()),
            (v3, CHAIN, V3_NAME)
        );

        let refused = writer.exchange_target(999).unwrap_err();
        assert!(matches!(refused, DbError::MissingRow(_)), "got {refused:?}");
    }

    #[test]
    fn the_plan_reports_the_rows_a_reset_would_remove_and_writes_nothing() {
        let dir = TempDir::new().unwrap();
        let (path, v3, _v4) = two_exchange_database(dir.path());
        let before = whole_database(&path);

        let writer = PoolLifecycleWriter::open(&path).unwrap();
        let plan = writer.plan(v3).unwrap();
        let counts = plan.counts().to_vec();
        let exchange = plan.exchange().clone();
        drop(writer);

        assert_eq!(exchange.id, v3);
        assert_eq!(
            whole_database(&path),
            before,
            "a plan writes nothing: the file it previewed is the file it leaves"
        );

        let writer = PoolLifecycleWriter::open(&path).unwrap();
        let removed = writer
            .reset(v3, &seed(V3_NAME), &clear_request(&path, v3, None))
            .unwrap();
        drop(writer);

        assert_eq!(
            counts, removed.removed,
            "the preview counts the rows the reset's own transaction removes"
        );
        assert!(counts
            .iter()
            .any(|count| count.table == "pools" && count.rows == 1));
        assert!(counts
            .iter()
            .any(|count| count.table == "liquidity_positions" && count.rows == 1));
        assert!(
            counts
                .iter()
                .any(|count| count.table == "pool_exchange_continuous_frames" && count.rows == 1),
            "the exchange's continuous evidence is part of its populated state"
        );
    }

    #[test]
    fn reset_purges_one_exchange_and_leaves_every_other_projection_byte_identical() {
        let dir = TempDir::new().unwrap();
        let (path, v3, v4) = two_exchange_database(dir.path());
        let other_before = projection_of(&path, v4);
        assert!(
            other_before
                .iter()
                .any(|(table, rows)| table == "uniswap_v4_pools" && rows.len() == 1),
            "the untouched projection owns V4 rows before the reset"
        );

        let writer = PoolLifecycleWriter::open(&path).unwrap();
        let reset = writer
            .reset(v3, &seed(V3_NAME), &clear_request(&path, v3, None))
            .unwrap();
        drop(writer);

        assert_eq!(
            reset.facts,
            PoolExchangeResetFacts {
                exchange_activated: true,
                managers_retained: 0,
                cursor_origin: CursorOrigin::ColdBoot,
                last_update_block: None,
            },
            "the facts are read back from the transaction the reset wrote"
        );
        assert_eq!(
            reset.clear,
            PoolResetClearOutcome::NoRecord,
            "an exchange with no run record owes no acknowledgement"
        );
        assert_eq!(
            stored_cursor(&path, v3),
            (true, None, Some("cold_boot".to_string()), None),
            "the reset leaves the cold-boot claim a run resumes from"
        );
        assert_eq!(
            row_count(
                &path,
                "SELECT COUNT(*) FROM pools WHERE exchange_id = ?1",
                params![v3]
            ),
            0,
            "the purged exchange holds no pool row"
        );
        assert_eq!(
            row_count(
                &path,
                "SELECT COUNT(*) FROM uniswap_v3_pools WHERE pool_id IN \
                 (SELECT id FROM pools WHERE exchange_id = ?1)",
                params![v3]
            ),
            0
        );
        assert_eq!(
            row_count(
                &path,
                "SELECT COUNT(*) FROM pool_exchange_continuous_frames WHERE exchange_id = ?1",
                params![v3]
            ),
            0
        );
        assert_eq!(
            row_count(
                &path,
                "SELECT COUNT(*) FROM pool_sync_cursors WHERE exchange_id = ?1",
                params![v3]
            ),
            0,
            "the target exchange's cursor rows are physically gone"
        );
        assert_eq!(
            row_count(
                &path,
                "SELECT COUNT(*) FROM pool_sync_event_receipts WHERE exchange_id = ?1",
                params![v3]
            ),
            0,
            "the target exchange's event receipt rows are physically gone"
        );

        assert_eq!(
            projection_of(&path, v4),
            other_before,
            "every row of the other exchange's projection is byte-identical"
        );
        assert_eq!(
            row_count(&path, "SELECT COUNT(*) FROM exchanges", []),
            2,
            "the reset never inserts a sibling exchange"
        );
        assert_eq!(
            row_count(&path, "SELECT COUNT(*) FROM erc20_tokens", []),
            2,
            "the chain's shared token rows survive"
        );
    }

    /// Boundary-15 C1: a pool reset must retire the exchange's durable scan
    /// frontier with the rest of its projection, and a dry-run must count it.
    /// Another exchange's frontier row survives byte-identically.
    #[test]
    fn reset_purges_only_the_target_exchange_scan_frontier_and_plan_counts_it() {
        let dir = TempDir::new().unwrap();
        let (path, v3, v4) = two_exchange_database(dir.path());
        let target_coordinate =
            BlockCoordinate::new(u64::try_from(WARM).unwrap(), B256::repeat_byte(0xAA));
        let sibling_coordinate =
            BlockCoordinate::new(u64::try_from(WARM).unwrap(), B256::repeat_byte(0xBB));
        {
            let (updater, _state) = PoolUpdaterDb::open(&path).unwrap();
            updater
                .advance_exchange_scan_frontier(
                    v3,
                    &ScanFrontierAdvance::advance(target_coordinate, ScanFrontierOrigin::Genesis),
                )
                .unwrap();
            updater
                .advance_exchange_scan_frontier(
                    v4,
                    &ScanFrontierAdvance::advance(sibling_coordinate, ScanFrontierOrigin::Windowed),
                )
                .unwrap();
        }
        let sibling_row = rows(
            &path,
            "SELECT * FROM exchange_scan_frontiers WHERE exchange_id = ?1",
            params![v4],
        );
        assert_eq!(sibling_row.len(), 1, "the sibling frontier row is seeded");
        let sibling_projection_before = projection_of(&path, v4);
        let before = whole_database(&path);

        let writer = PoolLifecycleWriter::open(&path).unwrap();
        let plan = writer.plan(v3).unwrap();
        let counts = plan.counts().to_vec();
        drop(writer);
        assert_eq!(
            whole_database(&path),
            before,
            "the dry-run preview writes nothing"
        );
        assert!(
            counts
                .iter()
                .any(|count| count.table == "exchange_scan_frontiers" && count.rows == 1),
            "the dry-run counts the target exchange's frontier row: {counts:?}"
        );

        let writer = PoolLifecycleWriter::open(&path).unwrap();
        let reset = writer
            .reset(v3, &seed(V3_NAME), &clear_request(&path, v3, None))
            .unwrap();
        drop(writer);
        assert_eq!(counts, reset.removed);
        assert!(
            reset
                .removed
                .iter()
                .any(|count| count.table == "exchange_scan_frontiers" && count.rows == 1),
            "the reset removed exactly the target frontier row: {:?}",
            reset.removed
        );
        assert_eq!(
            row_count(
                &path,
                "SELECT COUNT(*) FROM exchange_scan_frontiers WHERE exchange_id = ?1",
                params![v3]
            ),
            0,
            "the target exchange's scan frontier is gone"
        );
        assert_eq!(
            rows(
                &path,
                "SELECT * FROM exchange_scan_frontiers WHERE exchange_id = ?1",
                params![v4]
            ),
            sibling_row,
            "the sibling exchange's frontier row is byte-identical"
        );
        assert_eq!(
            projection_of(&path, v4),
            sibling_projection_before,
            "the whole sibling projection, including its frontier, is byte-identical"
        );
        let (restarted, _state) = PoolUpdaterDb::open_read_only(&path).unwrap();
        assert_eq!(
            restarted.exchange_scan_frontier(v3).unwrap(),
            None,
            "the production scan-frontier read door answers None for the reset exchange"
        );
        assert_eq!(
            restarted.exchange_scan_frontier(v4).unwrap(),
            Some(ScanFrontier::new(
                sibling_coordinate,
                ScanFrontierOrigin::Windowed
            )),
            "the sibling frontier remains readable through the production door"
        );
    }

    #[test]
    fn reset_of_the_v4_exchange_clears_its_managed_pools_and_leaves_the_v3_projection_alone() {
        let dir = TempDir::new().unwrap();
        let (path, v3, v4) = two_exchange_database(dir.path());
        let other_before = projection_of(&path, v3);

        let writer = PoolLifecycleWriter::open(&path).unwrap();
        let reset = writer
            .reset(v4, &seed(V4_NAME), &clear_request(&path, v4, None))
            .unwrap();
        drop(writer);

        assert_eq!(
            reset.facts,
            PoolExchangeResetFacts {
                exchange_activated: true,
                managers_retained: 1,
                cursor_origin: CursorOrigin::ColdBoot,
                last_update_block: None,
            },
            "the V4 manager that anchors the cold boot survives the purge"
        );
        assert_eq!(
            row_count(
                &path,
                "SELECT COUNT(*) FROM managed_pools WHERE manager_id IN \
                 (SELECT id FROM pool_managers WHERE exchange_id = ?1)",
                params![v4]
            ),
            0
        );
        assert_eq!(
            row_count(&path, "SELECT COUNT(*) FROM uniswap_v4_pools", []),
            0
        );
        assert_eq!(
            projection_of(&path, v3),
            other_before,
            "the V3 exchange's projection and its tick map are byte-identical"
        );
    }

    #[test]
    fn reset_refuses_a_foreign_name_and_rolls_every_write_back() {
        let dir = TempDir::new().unwrap();
        let (path, v3, v4) = two_exchange_database(dir.path());
        let before = whole_database(&path);

        let writer = PoolLifecycleWriter::open(&path).unwrap();
        let refused = writer
            .reset(v3, &seed(V4_NAME), &clear_request(&path, v3, None))
            .unwrap_err();
        drop(writer);

        assert!(
            matches!(
                &refused,
                PoolResetError::Database(DbError::Decode(message))
                    if message.contains("names another row")
            ),
            "got {refused:?}"
        );
        assert_eq!(
            whole_database(&path),
            before,
            "the refused re-seed rolls the purge, the rewind, and the activation back"
        );
        assert_eq!(
            stored_cursor(&path, v3).1,
            Some(WARM),
            "the refused reset leaves the committed cursor in place ({v4} untouched)"
        );
    }

    #[test]
    fn a_reset_resolves_the_ambiguous_cursor_activation_refuses() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());
        let exchange_id = activate(&path, V3_NAME, V3_FACTORY, None);
        populate_v3(
            &path,
            exchange_id,
            "0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640",
        );
        {
            let conn = connection(&path);
            conn.execute(
                "UPDATE exchanges SET cursor_origin = NULL WHERE id = ?1",
                params![exchange_id],
            )
            .unwrap();
        }
        ExchangeConfigWriter::open(&path)
            .unwrap()
            .deactivate_named(CHAIN, V3_NAME)
            .unwrap();
        assert!(
            matches!(
                ExchangeConfigWriter::open(&path)
                    .unwrap()
                    .activate(&seed(V3_NAME)),
                Err(DbError::CursorResetRequired { .. })
            ),
            "a marker with no completeness claim is the state only a reset resolves"
        );

        let writer = PoolLifecycleWriter::open(&path).unwrap();
        writer
            .reset(
                exchange_id,
                &seed(V3_NAME),
                &clear_request(&path, exchange_id, None),
            )
            .unwrap();
        drop(writer);

        assert_eq!(
            stored_cursor(&path, exchange_id),
            (true, None, Some("cold_boot".to_string()), None),
            "the reset states the complete cold-boot triple"
        );
        let deactivated = ExchangeConfigWriter::open(&path)
            .unwrap()
            .deactivate_named(CHAIN, V3_NAME)
            .unwrap();
        assert!(
            matches!(
                deactivated,
                crate::exchange_config::ExchangeDeactivation::Deactivated { exchange_id: id }
                    if id == exchange_id
            ),
            "got {deactivated:?}"
        );
        assert!(
            !ExchangeConfigWriter::open(&path)
                .unwrap()
                .activate(&seed(V3_NAME))
                .unwrap()
                .already_active,
            "the activation state machine accepts the cursor the reset left"
        );
    }

    #[test]
    fn the_next_run_reads_the_cold_boot_cursor_the_reset_left() {
        let dir = TempDir::new().unwrap();
        let (path, v3, _v4) = two_exchange_database(dir.path());
        let writer = PoolLifecycleWriter::open(&path).unwrap();
        writer.reset_exchange(v3, "pool reset", 4_000).unwrap();
        drop(writer);

        let (handle, _state) = PoolUpdaterDb::open_read_only(&path).unwrap();
        let cursors = handle.exchange_resume_cursors(CHAIN).unwrap();
        let by_name = |name: &str| cursors.iter().find(|cursor| cursor.name == name).unwrap();
        let reset_row = by_name(V3_NAME);
        assert_eq!(
            reset_row.total, 0,
            "the reset exchange has no registry subjects left"
        );
        assert_eq!(reset_row.min_synced_through, None);
        assert_eq!(
            row_count(
                &path,
                "SELECT COUNT(*) FROM pool_sync_cursors WHERE exchange_id = ?1",
                params![v3]
            ),
            0,
            "direct query: the reset exchange has no cursor rows left"
        );
        assert_eq!(
            row_count(
                &path,
                "SELECT COUNT(*) FROM pool_sync_event_receipts WHERE exchange_id = ?1",
                params![v3]
            ),
            0,
            "direct query: the reset exchange has no receipt rows left"
        );
        assert_eq!(
            row_count(
                &path,
                "SELECT COUNT(*) FROM pool_sync_cursors WHERE exchange_id = ?1",
                params![_v4]
            ),
            1,
            "the sibling exchange's cursor row is preserved"
        );
        assert_eq!(
            row_count(
                &path,
                "SELECT COUNT(*) FROM pool_sync_event_receipts WHERE exchange_id = ?1",
                params![_v4]
            ),
            1,
            "the sibling exchange's receipt row is preserved"
        );
        let sibling = by_name(V4_NAME);
        assert_eq!(sibling.total, 1);
        assert_eq!(sibling.ready, 1);
        assert_eq!(sibling.pending, 0);
        assert_eq!(
            sibling.min_synced_through,
            Some(WARM),
            "the other exchange's per-pool coverage is untouched"
        );
    }

    /// Direct-evidence proof (B18-S2): reset removes the target exchange's
    /// physical cursor and event-receipt rows, preserves the sibling's rows
    /// byte-identically, and the dry-run plan counts both removals.
    #[test]
    fn reset_purges_target_cursors_and_receipts_and_plan_counts_them() {
        let dir = TempDir::new().unwrap();
        let (path, v3, v4) = two_exchange_database(dir.path());
        let sibling_cursors = rows(
            &path,
            "SELECT * FROM pool_sync_cursors WHERE exchange_id = ?1 ORDER BY rowid",
            params![v4],
        );
        let sibling_receipts = rows(
            &path,
            "SELECT * FROM pool_sync_event_receipts WHERE exchange_id = ?1 ORDER BY rowid",
            params![v4],
        );
        assert_eq!(sibling_cursors.len(), 1, "sibling cursor row seeded");
        assert_eq!(sibling_receipts.len(), 1, "sibling receipt row seeded");
        let sibling_projection_before = projection_of(&path, v4);
        let before = whole_database(&path);

        let writer = PoolLifecycleWriter::open(&path).unwrap();
        let plan = writer.plan(v3).unwrap();
        let counts = plan.counts().to_vec();
        drop(writer);
        assert_eq!(
            whole_database(&path),
            before,
            "the dry-run preview writes nothing"
        );
        for table in ["pool_sync_cursors", "pool_sync_event_receipts"] {
            assert!(
                counts
                    .iter()
                    .any(|count| count.table == table && count.rows == 1),
                "the dry-run counts the target {table} row: {counts:?}"
            );
        }

        let writer = PoolLifecycleWriter::open(&path).unwrap();
        let reset = writer
            .reset(v3, &seed(V3_NAME), &clear_request(&path, v3, None))
            .unwrap();
        drop(writer);
        assert_eq!(counts, reset.removed);
        for table in ["pool_sync_cursors", "pool_sync_event_receipts"] {
            assert!(
                reset
                    .removed
                    .iter()
                    .any(|count| count.table == table && count.rows == 1),
                "the reset removed exactly the target {table} row: {:?}",
                reset.removed
            );
            assert_eq!(
                row_count(
                    &path,
                    &format!("SELECT COUNT(*) FROM {table} WHERE exchange_id = ?1"),
                    params![v3]
                ),
                0,
                "direct query: target {table} rows are gone"
            );
        }
        assert_eq!(
            rows(
                &path,
                "SELECT * FROM pool_sync_cursors WHERE exchange_id = ?1 ORDER BY rowid",
                params![v4]
            ),
            sibling_cursors,
            "the sibling cursor row is byte-identical"
        );
        assert_eq!(
            rows(
                &path,
                "SELECT * FROM pool_sync_event_receipts WHERE exchange_id = ?1 ORDER BY rowid",
                params![v4]
            ),
            sibling_receipts,
            "the sibling receipt row is byte-identical"
        );
        assert_eq!(
            projection_of(&path, v4),
            sibling_projection_before,
            "the whole sibling projection, including cursor and receipt rows, is byte-identical"
        );
    }

    #[test]
    fn the_next_run_acquires_the_cold_boot_cursor_and_no_position() {
        let dir = TempDir::new().unwrap();
        let (path, v3, _v4) = two_exchange_database(dir.path());
        let writer = PoolLifecycleWriter::open(&path).unwrap();
        writer.reset_exchange(v3, "pool reset", 4_000).unwrap();
        drop(writer);

        let projection = ProjectionId::pool_exchange(&path, CHAIN, v3).unwrap();
        let guard =
            ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection)).unwrap();
        let (handle, _state) = PoolUpdaterDb::open(&path).unwrap();
        let registry = RunRegistry::new(&path).unwrap();
        let run = crate::sync::PoolChunkWriter::acquire(
            &handle,
            &registry,
            guard,
            &RunStart {
                mode: Mode::Continuous,
                target_spec: Some("21000000".to_string()),
                family: Some("pool".to_string()),
                pending_action_resolved: false,
                now_ms: 6_000,
            },
        )
        .unwrap();

        let cursor = run.cursor(&projection).unwrap();
        assert_eq!(
            cursor.origin(),
            CursorOrigin::ColdBoot,
            "the acquired run reads the bootstrap claim the reset left"
        );
        assert_eq!(
            cursor.height(),
            None,
            "a cold boot claims no position, so the run starts at the bootstrap block"
        );
    }

    /// One terminal `ResetRequired` run on `exchange_id`'s projection, recorded
    /// through the registry's own admission and stop doors.
    fn stopped_run(path: &Path, exchange_id: i64) -> RunRecord {
        let projection = ProjectionId::pool_exchange(path, CHAIN, exchange_id).unwrap();
        let registry = RunRegistry::new(path).unwrap();
        let guard =
            ProjectionWriterGuard::acquire(path, std::slice::from_ref(&projection)).unwrap();
        let mut conn = connection(path);
        let started = registry
            .start(
                &mut conn,
                &guard,
                RunStart {
                    mode: Mode::Continuous,
                    target_spec: Some("21000000".to_string()),
                    family: Some("pool".to_string()),
                    pending_action_resolved: false,
                    now_ms: 1_000,
                },
            )
            .unwrap();
        registry
            .stop(
                &mut conn,
                &started,
                RunOutcome {
                    reason: StopReason::ResetRequired,
                    last_error: None,
                },
                2_000,
            )
            .unwrap()[0]
            .clone()
    }

    #[test]
    fn reset_acknowledges_the_record_that_declares_it_in_the_purge_transaction() {
        let dir = TempDir::new().unwrap();
        let (path, v3, _v4) = two_exchange_database(dir.path());
        let record = stopped_run(&path, v3);
        assert_eq!(
            record.disposition,
            TerminalDisposition::InterventionRequired
        );
        assert_eq!(record.stop_reason, Some(StopReason::ResetRequired));

        let projection = ProjectionId::pool_exchange(&path, CHAIN, v3).unwrap();
        let writer = PoolLifecycleWriter::open(&path).unwrap();
        let observed = writer.record(&projection).unwrap().unwrap();
        let reset = writer
            .reset(
                v3,
                &seed(V3_NAME),
                &clear_request(&path, v3, Some(observed.record_version)),
            )
            .unwrap();
        drop(writer);

        assert_eq!(
            reset.clear,
            PoolResetClearOutcome::Acknowledged {
                record_version: observed.record_version + 1
            },
            "the acknowledgement is pinned to the version the clear produced"
        );

        let registry = RunRegistry::new(&path).unwrap();
        let after = registry
            .load(&connection(&path), &projection)
            .unwrap()
            .unwrap();
        assert!(after.clear_satisfied(), "the record admits a restart");

        let guard =
            ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection)).unwrap();
        let mut conn = connection(&path);
        assert!(
            registry
                .start(
                    &mut conn,
                    &guard,
                    RunStart {
                        mode: Mode::Continuous,
                        target_spec: Some("21000000".to_string()),
                        family: Some("pool".to_string()),
                        pending_action_resolved: false,
                        now_ms: 5_000,
                    },
                )
                .is_ok(),
            "the next acquisition is admitted with no manual clear"
        );
    }

    #[test]
    fn reset_reports_other_interventions_and_absent_records_without_acknowledging() {
        let dir = TempDir::new().unwrap();
        let (path, v3, v4) = two_exchange_database(dir.path());
        let other = stopped_run(&path, v4);
        assert_eq!(other.stop_reason, Some(StopReason::ResetRequired));

        let writer = PoolLifecycleWriter::open(&path).unwrap();
        let projection = ProjectionId::pool_exchange(&path, CHAIN, v3).unwrap();
        assert_eq!(
            writer.record(&projection).unwrap(),
            None,
            "the reset target carries no record"
        );
        let reset = writer
            .reset(v3, &seed(V3_NAME), &clear_request(&path, v3, None))
            .unwrap();
        drop(writer);
        assert_eq!(reset.clear, PoolResetClearOutcome::NoRecord);

        let still_blocked = RunRegistry::new(&path)
            .unwrap()
            .load(
                &connection(&path),
                &ProjectionId::pool_exchange(&path, CHAIN, v4).unwrap(),
            )
            .unwrap()
            .unwrap();
        assert!(
            !still_blocked.clear_satisfied(),
            "another exchange's intervention is not this reset's to clear"
        );
    }

    #[test]
    fn reset_refuses_a_record_that_moved_under_the_hold() {
        let dir = TempDir::new().unwrap();
        let (path, v3, _v4) = two_exchange_database(dir.path());
        let record = stopped_run(&path, v3);
        let before = whole_database(&path);

        let writer = PoolLifecycleWriter::open(&path).unwrap();
        let refused = writer
            .reset(
                v3,
                &seed(V3_NAME),
                &clear_request(&path, v3, Some(record.record_version + 1)),
            )
            .unwrap_err();
        drop(writer);

        assert!(
            matches!(
                refused,
                PoolResetError::Coordination(SyncError::RecordChanged { .. })
            ),
            "got {refused:?}"
        );
        assert_eq!(
            whole_database(&path),
            before,
            "a clear that refuses rolls the purge back with it"
        );
    }

    /// A registry row the deleted backfill mode wrote for one exchange: the
    /// disaster door must open on state it cannot run, and clear it.
    fn seed_pre_cutover_record(path: &Path, exchange_id: i64, cursor: i64) {
        let projection = ProjectionId::pool_exchange(path, CHAIN, exchange_id).unwrap();
        connection(path)
            .execute(
                "INSERT INTO updater_run_registry (projection_key, database_identity, run_id, \
                 writer_epoch, process_id, mode, lifecycle, stop_reason, cursor, cursor_origin, \
                 disposition, record_origin, record_version) \
                 VALUES (?1, ?2, 7, 1, 4242, 'backfill', 'stopped', 'target_complete', ?3, \
                 'forward', 'clean', 'run_owned', 3)",
                params![projection.key(), path.display().to_string(), cursor],
            )
            .unwrap();
    }

    fn run_request(now_ms: i64) -> RunStart {
        RunStart {
            mode: Mode::Continuous,
            target_spec: Some("finalized".to_string()),
            family: Some("pool".to_string()),
            pending_action_resolved: false,
            now_ms,
        }
    }

    #[test]
    fn reset_opens_on_a_pre_cutover_record_and_admits_the_next_run() {
        let dir = TempDir::new().unwrap();
        let (path, v3, _v4) = two_exchange_database(dir.path());
        seed_pre_cutover_record(&path, v3, WARM);
        let projection = ProjectionId::pool_exchange(&path, CHAIN, v3).unwrap();

        let writer = PoolLifecycleWriter::open(&path).unwrap();
        let recorded = writer.record(&projection).unwrap().unwrap();
        assert_eq!(
            recorded.mode.as_ref().map(RecordedMode::as_str),
            Some("backfill")
        );
        let plan = writer.plan(v3).unwrap();
        assert!(
            !plan.counts().is_empty(),
            "the preview opens on the garbled state"
        );
        let reset = writer
            .reset(
                v3,
                &seed(V3_NAME),
                &clear_request(&path, v3, Some(recorded.record_version)),
            )
            .unwrap();
        drop(writer);
        assert_eq!(
            reset.clear,
            PoolResetClearOutcome::HistoricalCleared { record_version: 4 },
            "a reset acknowledges a record no run can advance under"
        );
        assert_eq!(
            stored_cursor(&path, v3),
            (true, None, Some("cold_boot".to_string()), None),
            "the purge and the cold-boot re-seed commit with the clear"
        );

        let guard =
            ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection)).unwrap();
        let mut conn = Connection::open(&path).unwrap();
        RunRegistry::new(&path)
            .unwrap()
            .start(&mut conn, &guard, run_request(4_000))
            .unwrap();
    }
}
