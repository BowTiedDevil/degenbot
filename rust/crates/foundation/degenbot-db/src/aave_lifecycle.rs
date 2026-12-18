//! The Aave market-lifecycle capability: one private write connection, the
//! database's EXCLUSIVE maintenance hold, and the three operations a market's
//! lifecycle owns — activation, deactivation, and reset.
//!
//! A market's lifecycle states the substrate every later write depends on: the
//! `aave_v3_markets` row, its `POOL_ADDRESS_PROVIDER` contract row, the chain's
//! GHO `erc20_tokens` row, the bare `aave_gho_tokens` row beside it, and the
//! cold-boot cursor triple. A reset is those same facts over a purged market
//! (the glossary's "market reset": structurally identical to a freshly activated
//! one), which is why the purge and the activation seed are composed inside ONE
//! transaction here instead of in a caller.
//!
//! A reset is also the administrative clear `StopReason::ResetRequired`
//! declares, so the SAME transaction acknowledges the market's run record
//! through the registry's own machinery ([`AaveResetClear`]). The clear and the
//! cold-boot state it authorizes therefore commit together, and a record that
//! moved under the hold refuses the acknowledgement and rolls the purge back
//! with it.
//!
//! # Why this is exclusive maintenance
//!
//! The purge deletes rows an active run is applying to, and the activation
//! completes the very row a run reads its cursor from. This capability therefore
//! takes the EXCLUSIVE maintenance hold ([`MaintenanceGuard`]) for its lifetime:
//! every durable participant — a run's projection writer guard, a held read, a
//! read session, a metadata write, a backup — takes the shared hold of the same
//! fence, so the exclusive hold already excludes them all and is refused while
//! they hold.
//!
//! The hold is taken BEFORE the write connection is opened, so a database a
//! maintenance operation is reshaping is never opened for a write, and both live
//! inside the capability. The hold may outlive a chain read — activation and
//! reset fetch their metadata between opening and writing — but no `rusqlite`
//! transaction or connection guard does: each operation's transaction opens and
//! commits inside one synchronous frame.
//!
//! # What this capability is not
//!
//! It is not the cold-boot bootstrap: `ProxyCreated` contract resolution writes
//! inside the backfill writer's own transaction, never under this hold. It is not
//! an RPC door either: `degenbot-db` has no `degenbot-rpc` dependency (ADR-005),
//! so the caller fetches the chain's market name and the GHO token's metadata and
//! states them as an [`AaveActivationSeed`].
//!
//! # The private connection
//!
//! The connection never escapes and no general write door exists on the type:
//!
//! ```compile_fail
//! use degenbot_db::aave_lifecycle::AaveLifecycleWriter;
//!
//! fn raw(writer: &AaveLifecycleWriter) {
//!     let _connection = writer.connection();
//! }
//! ```
//!
//! ```compile_fail
//! use degenbot_db::aave_lifecycle::AaveLifecycleWriter;
//!
//! fn lock(writer: &AaveLifecycleWriter) {
//!     let _guard = writer.lock();
//! }
//! ```
//!
//! ```compile_fail
//! use degenbot_db::aave_lifecycle::AaveLifecycleWriter;
//!
//! fn general(writer: &AaveLifecycleWriter) {
//!     writer.execute("DELETE FROM aave_v3_markets", []);
//! }
//! ```

use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::maintenance::MaintenanceGuard;
use crate::ops::canonical_database_path;
use crate::rows::AaveV3MarketRow;
use crate::sync::{
    Acknowledge, DeclaredClear, ProjectionId, RunRecord, RunRegistry, SyncError,
    TerminalDisposition,
};
use crate::write::AaveMarketPurgeCount;

/// The chain-derived facts one activation — or one reset's re-seed — states.
///
/// Every field is fetched from the chain by the caller (the market's
/// `getMarketId()`, the GHO token's metadata) or is the deployment's own
/// constant; this capability reads no chain and infers no value.
#[derive(Clone, Copy, Debug)]
pub struct AaveActivationSeed<'a> {
    /// The chain the market belongs to.
    pub chain_id: i64,
    /// The market's on-chain name (the `getMarketId()` answer).
    pub market_name: &'a str,
    /// The `PoolAddressProvider` contract address; stored verbatim.
    pub pool_address_provider: &'a str,
    /// The chain's GHO token address; stored verbatim.
    pub gho_token_address: &'a str,
    /// The GHO token's `name()`, NULL for an established nonconforming token.
    pub gho_name: Option<&'a str>,
    /// The GHO token's `symbol()`, absent under the same rule.
    pub gho_symbol: Option<&'a str>,
    /// The GHO token's `decimals()`. `None` writes a NULL decimals column
    /// (permitted for fixture seeds; production activation callers supply
    /// `Some`).
    pub gho_decimals: Option<i64>,
    /// The deployment block the market's cold-boot cursor is stamped at.
    pub bootstrap_block: i64,
}

/// What one activation did: the row it seeded or completed, and whether it
/// created that row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AaveMarketActivated {
    /// The `aave_v3_markets.id` the seed wrote.
    pub market_id: i64,
    /// `true` when the seed inserted the market row, `false` when it completed a
    /// row that already existed (a re-activation).
    pub created: bool,
}

/// The facts a reset verifies by reading the transaction it just wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AaveMarketResetFacts {
    /// The market row's `active` flag after the reset — read from the row, not
    /// assumed.
    pub market_activated: bool,
    /// Whether the `POOL_ADDRESS_PROVIDER` contract row is present after the
    /// reset. That row is the cold-boot bootstrap's fetch anchor.
    pub contract_row_present: bool,
    /// The cursor (`last_update_block`) the reset left — the bootstrap block on
    /// the shipped deployment, or `None` when the row carries no stamp.
    pub last_update_block: Option<u64>,
}

/// The record clear a reset states for the market it rewinds.
///
/// `StopReason::ResetRequired` names `degenbot aave reset` as its
/// administrative clear, so a reset acknowledges the market's own run record in
/// the transaction that purges the market. `expected_version` is the version the
/// caller read under this capability's maintenance hold: the transaction refuses
/// a record that moved since, and the purge rolls back with the refusal.
#[derive(Clone, Copy, Debug)]
pub struct AaveResetClear<'a> {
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
pub enum AaveResetClearOutcome {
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
pub enum AaveResetError {
    /// The database's own refusal.
    #[error(transparent)]
    Database(#[from] DbError),
    /// The record the reset would clear moved under it.
    #[error(transparent)]
    Coordination(#[from] SyncError),
}

/// What one market reset removed, the facts it read back from the same
/// transaction, and what it did about the market's run record.
#[derive(Clone, Debug)]
pub struct AaveMarketReset {
    /// The per-relation row counts the purge removed.
    pub removed: Vec<AaveMarketPurgeCount>,
    /// The cold-boot substrate the same transaction left behind.
    pub facts: AaveMarketResetFacts,
    /// The acknowledgement the same transaction wrote, when one was owed.
    pub clear: AaveResetClearOutcome,
}

/// The market-lifecycle capability: one write connection plus the database's
/// exclusive maintenance hold for its whole lifetime.
///
/// See this module's documentation for what it deliberately has no access to;
/// the type is the boundary, not a convention.
pub struct AaveLifecycleWriter {
    connection: Mutex<Connection>,
    database: PathBuf,
    maintenance: MaintenanceGuard,
}

impl AaveLifecycleWriter {
    /// Open the lifecycle capability over `path`.
    ///
    /// The exclusive maintenance hold is taken BEFORE the connection is opened,
    /// and it lives exactly as long as the capability does. An in-memory database
    /// has no file to fence, so it takes the in-memory hold — the same shape
    /// [`MetadataWriter::open`][crate::metadata::MetadataWriter::open] uses.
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

    /// The market row `market_id` names, read before any chain read: an
    /// activation or reset resolves its target (the market's chain, its name, its
    /// cursor) here, so an unknown id costs no RPC and no write.
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] when no market row matches `market_id`, or
    /// [`DbError::Sqlite`] on a query failure.
    pub fn market_target(&self, market_id: i64) -> Result<AaveV3MarketRow, DbError> {
        let connection = self.connection.lock();
        DegenbotDb::fetch_aave_market_row_on_conn(&connection, market_id)?.ok_or_else(|| {
            DbError::MissingRow(format!("aave_v3_markets id={market_id} (lifecycle target)"))
        })
    }

    /// Seed (or re-activate) the market `seed` states in ONE transaction, and
    /// report whether the row was created.
    ///
    /// Idempotent: an existing `(chain_id, market_name)` row is completed rather
    /// than duplicated, and its committed cursor is never rewound.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a statement failure (nothing is written), and
    /// [`DbError::MissingRow`] when the completion's own cursor write finds no
    /// row (the whole seed rolls back).
    pub fn activate(&self, seed: &AaveActivationSeed<'_>) -> Result<AaveMarketActivated, DbError> {
        let mut connection = self.connection.lock();
        let transaction = connection.transaction()?;
        let (market_id, created) = seed_market(&transaction, seed)?;
        transaction.commit()?;
        Ok(AaveMarketActivated { market_id, created })
    }

    /// Set `active = false` for `market_id` in ONE transaction.
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] when no market row matches `market_id` (nothing is
    /// written), or [`DbError::Sqlite`] on a statement failure.
    pub fn deactivate(&self, market_id: i64) -> Result<(), DbError> {
        let mut connection = self.connection.lock();
        let transaction = connection.transaction()?;
        deactivate_market(&transaction, market_id)?;
        transaction.commit()?;
        Ok(())
    }

    /// The run record `projection` carries, read under this capability's
    /// maintenance hold: the version a reset states, so the acknowledgement it
    /// writes is pinned to a version read under the same hold that authorizes
    /// the write.
    ///
    /// # Errors
    ///
    /// [`SyncError::DatabaseMismatch`] when `projection` belongs to another
    /// database, or [`SyncError::Db`] on a query failure.
    pub fn record(&self, projection: &ProjectionId) -> Result<Option<RunRecord>, SyncError> {
        let connection = self.connection.lock();
        RunRegistry::new(&self.database)?.load_record_on(&connection, projection)
    }

    /// Purge `market_id`, re-seed its cold-boot substrate from `seed`, and
    /// acknowledge the run record `clear` names — all in ONE transaction —
    /// returning the counts the purge removed, the facts that transaction left
    /// behind, and the clear it wrote.
    ///
    /// The re-seed keys the market by its on-chain name, so a name that resolves
    /// to another row is refused rather than reported as a half-reset — and the
    /// refusal rolls the purge back with it. The acknowledgement is the same
    /// guarantee for the record: a record that moved since `clear`'s caller read
    /// it refuses the clear, and the purge rolls back with the refusal, so the
    /// cold-boot state and the clearance it authorizes can never separate.
    ///
    /// A record that owes no clear — none exists, its disposition is not
    /// `InterventionRequired`, or it declares another administrative clear —
    /// writes nothing and is reported as such; only the outcome the record
    /// declares is ever acknowledged.
    ///
    /// # Errors
    ///
    /// [`AaveResetError::Database`] with [`DbError::MissingRow`] when no market
    /// row matches `market_id`, [`DbError::Decode`] when the seed's market name
    /// resolves to another row, or [`DbError::Sqlite`] on a statement failure;
    /// [`AaveResetError::Coordination`] when the projection belongs to another
    /// database or the record moved under the reset. Every arm leaves the
    /// database byte-identical.
    pub fn reset(
        &self,
        market_id: i64,
        seed: &AaveActivationSeed<'_>,
        clear: &AaveResetClear<'_>,
    ) -> Result<AaveMarketReset, AaveResetError> {
        let registry = RunRegistry::new(&self.database)?;
        let mut connection = self.connection.lock();
        let transaction = connection.transaction().map_err(DbError::from)?;
        let removed = DegenbotDb::count_aave_market_rows_on_conn(&transaction, market_id)?;
        let facts = purge_and_reseed(&transaction, market_id, seed)?;
        let cleared = clear_record(&registry, &transaction, &self.maintenance, clear)?;
        transaction.commit().map_err(DbError::from)?;
        Ok(AaveMarketReset {
            removed,
            facts,
            clear: cleared,
        })
    }
}

/// The fixture-lane seed door: the one-transaction activation substrate
/// [`AaveLifecycleWriter::activate`] owns, handed to a caller that owns its own
/// transaction.
///
/// A recorded capture's harness market is ONE unit — the activation substrate,
/// its warm-boot contract rows, its `Forward` claim, and its reserves — so the
/// fixture capability composes them itself, exactly as the `sql-ledger` seed
/// codecs do. Fixture builds only; no default build carries it.
///
/// # Errors
///
/// See [`AaveLifecycleWriter::activate`].
#[cfg(feature = "sql-ledger")]
pub(crate) fn seed_market_activation_on_conn(
    conn: &Connection,
    seed: &AaveActivationSeed<'_>,
) -> Result<i64, DbError> {
    seed_market(conn, seed).map(|(market_id, _created)| market_id)
}

/// Seed (or complete) the market `seed` states on `conn`, reporting whether the
/// row was created.
///
/// An existing row is COMPLETED: it flips active and gains the substrate the
/// auto-registration seam's bare row lacks (the address-provider contract row
/// and the GHO token rows), and its bootstrap stamp is written ONLY when the row
/// carries none — re-running an activation must never rewind a committed cursor,
/// and a bare row needs the cold-boot triple to be usable.
fn seed_market(conn: &Connection, seed: &AaveActivationSeed<'_>) -> Result<(i64, bool), DbError> {
    let existing: Option<i64> = conn
        .query_row(
            "SELECT id FROM aave_v3_markets WHERE chain_id = ?1 AND name = ?2",
            params![seed.chain_id, seed.market_name],
            |row| row.get(0),
        )
        .optional()?;

    let Some(market_id) = existing else {
        conn.execute(
            "INSERT INTO aave_v3_markets \
                 (chain_id, name, active, last_update_block, last_update_block_hash, \
                  cursor_origin) \
                 VALUES (?1, ?2, 1, ?3, NULL, 'cold_boot')",
            params![seed.chain_id, seed.market_name, seed.bootstrap_block],
        )?;
        let market_id = conn.last_insert_rowid();
        seed_substrate(conn, market_id, seed)?;
        return Ok((market_id, true));
    };

    conn.execute(
        "UPDATE aave_v3_markets SET active = 1 WHERE id = ?1",
        params![market_id],
    )?;
    seed_substrate(conn, market_id, seed)?;

    let stamp: Option<i64> = conn.query_row(
        "SELECT last_update_block FROM aave_v3_markets WHERE id = ?1",
        params![market_id],
        |row| row.get(0),
    )?;
    if stamp.is_none() {
        DegenbotDb::set_market_cold_boot_cursor_on_conn(conn, market_id, seed.bootstrap_block)?;
    }
    Ok((market_id, false))
}

/// The substrate every activation writes beside the market row: the address
/// provider's contract row, the GHO token row carrying the fetched metadata, and
/// the bare `aave_gho_tokens` row the GHO-config applies fill in later.
fn seed_substrate(
    conn: &Connection,
    market_id: i64,
    seed: &AaveActivationSeed<'_>,
) -> Result<(), DbError> {
    DegenbotDb::apply_contract_inserted_if_absent_on_conn(
        conn,
        market_id,
        "POOL_ADDRESS_PROVIDER",
        seed.pool_address_provider,
        None,
    )?;
    DegenbotDb::get_or_create_erc20_token_on_conn(
        conn,
        seed.chain_id,
        seed.gho_token_address,
        seed.gho_name,
        seed.gho_symbol,
        seed.gho_decimals,
    )?;
    DegenbotDb::get_or_create_gho_token_on_conn(conn, seed.chain_id, seed.gho_token_address)?;
    Ok(())
}

/// Set `active = false` for `market_id`, refusing an id with no row.
fn deactivate_market(conn: &Connection, market_id: i64) -> Result<(), DbError> {
    let updated = conn.execute(
        "UPDATE aave_v3_markets SET active = 0 WHERE id = ?1",
        params![market_id],
    )?;
    if updated == 0 {
        return Err(DbError::MissingRow(format!(
            "aave_v3_markets id={market_id} (deactivate target)"
        )));
    }
    Ok(())
}

/// Purge `market_id`, rewind it to the cold-boot cursor, re-seed its substrate,
/// and read the facts back — all on the caller's transaction.
fn purge_and_reseed(
    conn: &Connection,
    market_id: i64,
    seed: &AaveActivationSeed<'_>,
) -> Result<AaveMarketResetFacts, DbError> {
    DegenbotDb::reset_aave_market_on_conn(conn, market_id, seed.bootstrap_block)?;

    let (reseeded_id, _created) = seed_market(conn, seed)?;
    if reseeded_id != market_id {
        return Err(DbError::Decode(format!(
            "reset of market {market_id} re-seeded id {reseeded_id}: the on-chain name {} names another row",
            seed.market_name
        )));
    }

    read_reset_facts(conn, market_id)
}

/// Acknowledge the record `clear` names on the caller's transaction, or state
/// why no acknowledgement is owed.
fn clear_record(
    registry: &RunRegistry,
    conn: &Connection,
    maintenance: &MaintenanceGuard,
    clear: &AaveResetClear<'_>,
) -> Result<AaveResetClearOutcome, SyncError> {
    let Some(record) = registry.load_record_on(conn, clear.projection)? else {
        return match clear.expected_version {
            None => Ok(AaveResetClearOutcome::NoRecord),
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
                declared: DeclaredClear::AaveReset,
                now_ms: clear.now_ms,
            },
        )?;
        return Ok(AaveResetClearOutcome::HistoricalCleared {
            record_version: cleared.record_version,
        });
    }
    if record.disposition != TerminalDisposition::InterventionRequired {
        return Ok(AaveResetClearOutcome::NotBlocked {
            disposition: record.disposition,
        });
    }
    let declared = record.declared_clear()?;
    if declared != DeclaredClear::AaveReset {
        return Ok(AaveResetClearOutcome::OtherClear { declared });
    }
    let cleared = registry.acknowledge_in(
        conn,
        maintenance,
        clear.projection,
        Acknowledge {
            expected_version: record.record_version,
            reason: clear.reason.to_string(),
            declared: DeclaredClear::AaveReset,
            now_ms: clear.now_ms,
        },
    )?;
    Ok(AaveResetClearOutcome::Acknowledged {
        record_version: cleared.record_version,
    })
}

/// Read the reset facts from the transaction the reset wrote.
fn read_reset_facts(conn: &Connection, market_id: i64) -> Result<AaveMarketResetFacts, DbError> {
    let row: Option<(bool, Option<i64>)> = conn
        .query_row(
            "SELECT active, last_update_block FROM aave_v3_markets WHERE id = ?1",
            params![market_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;

    let (market_activated, stamp) = row.ok_or_else(|| {
        DbError::MissingRow(format!(
            "aave_v3_markets id={market_id} (reset verification)"
        ))
    })?;

    let contract_rows: i64 = conn.query_row(
        "SELECT COUNT(*) FROM aave_v3_contracts \
         WHERE market_id = ?1 AND name = 'POOL_ADDRESS_PROVIDER'",
        params![market_id],
        |r| r.get(0),
    )?;

    let last_update_block = match stamp {
        Some(value) => Some(u64::try_from(value).map_err(|_| {
            DbError::Decode(format!(
                "aave_v3_markets id={market_id} last_update_block {value} is negative"
            ))
        })?),
        None => None,
    };

    Ok(AaveMarketResetFacts {
        market_activated,
        contract_row_present: contract_rows > 0,
        last_update_block,
    })
}
#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::{Path, PathBuf};

    use rusqlite::Connection;
    use tempfile::TempDir;

    use super::*;
    use crate::maintenance::ParticipantGuard;
    use crate::sync::{
        Mode, ProjectionWriterGuard, RecordedMode, RunId, RunOutcome, RunStart, StopReason,
    };

    const CHAIN: i64 = 1;
    const NAME: &str = "Aave Ethereum Market";
    const OTHER_NAME: &str = "Some Other Market";
    const AP: &str = "0x2f39d218133AFaB8F2B819B1066c7E434Ad94E9e";
    const GHO: &str = "0x40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f";
    const BOOTSTRAP: i64 = 16_291_070;
    const WARM: i64 = 26_130_445;
    const POOL: &str = "0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2";

    fn database(dir: &Path) -> PathBuf {
        let path = dir.join("degenbot.db");
        crate::ops::create_new_database(&path).unwrap();
        path
    }

    fn seed(market_name: &str) -> AaveActivationSeed<'_> {
        AaveActivationSeed {
            chain_id: CHAIN,
            market_name,
            pool_address_provider: AP,
            gho_token_address: GHO,
            gho_name: Some("Gho Token"),
            gho_symbol: Some("GHO"),
            gho_decimals: Some(18),
            bootstrap_block: BOOTSTRAP,
        }
    }

    /// The market row and its cold-boot triple, as a fresh read handle sees them.
    fn stored_market(path: &Path, market_id: i64) -> (bool, Option<i64>, Option<String>, String) {
        let connection = Connection::open(path).unwrap();
        connection
            .query_row(
                "SELECT active, last_update_block, last_update_block_hash, cursor_origin \
                 FROM aave_v3_markets WHERE id = ?1",
                params![market_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap()
    }

    fn count(path: &Path, sql: &str, params: impl rusqlite::Params) -> i64 {
        Connection::open(path)
            .unwrap()
            .query_row(sql, params, |row| row.get(0))
            .unwrap()
    }

    fn market_rows(path: &Path) -> i64 {
        Connection::open(path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM aave_v3_markets", [], |row| row.get(0))
            .unwrap()
    }

    fn market_projection(path: &Path, market_id: i64) -> ProjectionId {
        ProjectionId::aave_market(path, market_id).unwrap()
    }

    /// Record one terminal run for `market_id` through the registry's own
    /// admission and stop doors, as the market's writer does.
    fn stopped_run(path: &Path, market_id: i64, reason: StopReason) -> RunRecord {
        let projection = market_projection(path, market_id);
        let registry = RunRegistry::new(path).unwrap();
        let guard =
            ProjectionWriterGuard::acquire(path, std::slice::from_ref(&projection)).unwrap();
        let mut connection = Connection::open(path).unwrap();
        let started = registry
            .start(
                &mut connection,
                &guard,
                RunStart {
                    mode: Mode::Continuous,
                    target_spec: Some("16291071".to_string()),
                    family: Some("aave".to_string()),
                    pending_action_resolved: false,
                    now_ms: 1_000,
                },
            )
            .unwrap();
        registry
            .stop(
                &mut connection,
                &started,
                RunOutcome {
                    reason,
                    last_error: None,
                },
                2_000,
            )
            .unwrap()[0]
            .clone()
    }

    /// The record `market_id`'s projection carries, as a fresh read sees it.
    fn stored_record(path: &Path, market_id: i64) -> RunRecord {
        RunRegistry::new(path)
            .unwrap()
            .load(
                &Connection::open(path).unwrap(),
                &market_projection(path, market_id),
            )
            .unwrap()
            .expect("the market's record")
    }

    fn clear_request(
        projection: &ProjectionId,
        expected_version: Option<i64>,
    ) -> AaveResetClear<'_> {
        AaveResetClear {
            projection,
            expected_version,
            reason: "aave reset",
            now_ms: 4_000,
        }
    }

    /// Insert one market-scoped contract row the purge removes, and advance the
    /// market's cursor as a committed sync would.
    fn populate(path: &Path, market_id: i64) {
        let (handle, _state) = crate::DegenbotDb::open_for_writes(path).unwrap();
        {
            let connection = handle.lock();
            crate::DegenbotDb::apply_contract_inserted_if_absent_on_conn(
                &connection,
                market_id,
                "POOL",
                POOL,
                Some(1),
            )
            .unwrap();
            crate::DegenbotDb::set_market_last_update_block_on_conn(&connection, market_id, WARM)
                .unwrap();
        }
    }

    #[test]
    fn activation_creates_the_market_and_its_cold_boot_substrate() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());

        let writer = AaveLifecycleWriter::open(&path).unwrap();
        assert_eq!(
            writer.database(),
            std::fs::canonicalize(&path).unwrap(),
            "the capability writes the canonical file"
        );
        let activated = writer.activate(&seed(NAME)).unwrap();
        drop(writer);

        assert!(activated.created, "the first activation creates the row");
        assert_eq!(
            stored_market(&path, activated.market_id),
            (true, Some(BOOTSTRAP), None, "cold_boot".to_string()),
            "the market is active and carries the cold-boot triple"
        );
        assert_eq!(
            count(
                &path,
                "SELECT COUNT(*) FROM aave_v3_contracts \
                 WHERE market_id = ?1 AND name = 'POOL_ADDRESS_PROVIDER' AND address = ?2",
                params![activated.market_id, AP]
            ),
            1,
            "the address-provider row is the cold-boot fetch anchor"
        );
        assert_eq!(
            count(
                &path,
                "SELECT COUNT(*) FROM aave_gho_tokens g \
                 JOIN erc20_tokens e ON e.id = g.token_id \
                 WHERE e.chain = ?1 AND e.address = ?2",
                params![CHAIN, GHO]
            ),
            1,
            "the bare GHO row is linked to the GHO token"
        );
        let (symbol, decimals): (String, i64) = Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT symbol, decimals FROM erc20_tokens WHERE chain = 1 AND address = ?1",
                params![GHO],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((symbol.as_str(), decimals), ("GHO", 18));
    }

    #[test]
    fn reactivation_completes_the_row_idempotently_without_rewinding_its_cursor() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());
        let writer = AaveLifecycleWriter::open(&path).unwrap();

        let first = writer.activate(&seed(NAME)).unwrap();
        writer.deactivate(first.market_id).unwrap();
        assert!(!stored_market(&path, first.market_id).0);

        let second = writer.activate(&seed(NAME)).unwrap();
        drop(writer);

        assert_eq!(
            (second.market_id, second.created),
            (first.market_id, false),
            "a re-activation reuses the row and reports it as pre-existing"
        );
        assert!(stored_market(&path, first.market_id).0);
        assert_eq!(
            count(
                &path,
                "SELECT COUNT(*) FROM aave_v3_contracts \
                 WHERE market_id = ?1 AND name = 'POOL_ADDRESS_PROVIDER'",
                params![first.market_id]
            ),
            1,
            "re-activation inserts no duplicate contract row"
        );

        populate(&path, first.market_id);
        let writer = AaveLifecycleWriter::open(&path).unwrap();
        writer.activate(&seed(NAME)).unwrap();
        drop(writer);
        assert_eq!(
            stored_market(&path, first.market_id).1,
            Some(WARM),
            "re-activating a committed market never rewinds its cursor"
        );
    }

    #[test]
    fn activation_completes_a_bare_pre_registered_market() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());
        let market_id = {
            let (handle, _state) = crate::DegenbotDb::open_for_writes(&path).unwrap();
            handle.register_aave_market(CHAIN, NAME).unwrap().0
        };
        assert_eq!(
            stored_market(&path, market_id),
            (false, None, None, "unknown".to_string()),
            "the auto-registration seam seeds an inactive bare row"
        );

        let writer = AaveLifecycleWriter::open(&path).unwrap();
        let activated = writer.activate(&seed(NAME)).unwrap();
        drop(writer);

        assert_eq!(
            (activated.market_id, activated.created),
            (market_id, false),
            "activation completes the registered row instead of inserting another"
        );
        assert_eq!(
            stored_market(&path, market_id),
            (true, Some(BOOTSTRAP), None, "cold_boot".to_string()),
            "a bare row gains the cold-boot triple"
        );
        assert_eq!(market_rows(&path), 1);
    }

    #[test]
    fn deactivation_flips_the_row_and_refuses_an_unknown_market() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());
        let writer = AaveLifecycleWriter::open(&path).unwrap();
        let market_id = writer.activate(&seed(NAME)).unwrap().market_id;

        writer.deactivate(market_id).unwrap();
        assert!(!stored_market(&path, market_id).0);

        let refused = writer.deactivate(market_id + 999).unwrap_err();
        assert!(matches!(refused, DbError::MissingRow(_)), "got {refused:?}");
    }

    #[test]
    fn the_capability_and_every_participant_exclude_each_other() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());

        let participant = ParticipantGuard::acquire(&path).unwrap();
        assert!(
            matches!(
                AaveLifecycleWriter::open(&path),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "a live participant refuses the capability"
        );
        drop(participant);

        let maintenance = MaintenanceGuard::acquire(&path).unwrap();
        assert!(
            matches!(
                AaveLifecycleWriter::open(&path),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "a maintenance operation refuses the capability"
        );
        drop(maintenance);

        let writer = AaveLifecycleWriter::open(&path).unwrap();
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
    fn the_market_target_is_a_typed_refusal_for_an_unknown_id() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());
        let writer = AaveLifecycleWriter::open(&path).unwrap();
        let market_id = writer.activate(&seed(NAME)).unwrap().market_id;

        let target = writer.market_target(market_id).unwrap();
        assert_eq!(
            (target.id, target.chain_id, target.name.as_str()),
            (market_id, CHAIN, NAME)
        );

        let refused = writer.market_target(999).unwrap_err();
        assert!(matches!(refused, DbError::MissingRow(_)), "got {refused:?}");
    }

    #[test]
    fn reset_facts_treat_a_duplicated_provider_row_as_present() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());
        let market_id = AaveLifecycleWriter::open(&path)
            .unwrap()
            .activate(&seed(NAME))
            .unwrap()
            .market_id;
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
                 VALUES (999, ?1, 'POOL_ADDRESS_PROVIDER', \
                         '0x00000000000000000000000000000000000000AA', 1)",
                params![market_id],
            )
            .unwrap();
        let facts = read_reset_facts(&connection, market_id).unwrap();
        assert!(
            facts.contract_row_present,
            "two POOL_ADDRESS_PROVIDER rows still mean the bootstrap anchor is present"
        );
    }

    #[test]
    fn reset_purges_reseeds_and_reads_its_own_facts() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());
        let market_id = AaveLifecycleWriter::open(&path)
            .unwrap()
            .activate(&seed(NAME))
            .unwrap()
            .market_id;
        populate(&path, market_id);

        let projection = market_projection(&path, market_id);
        let writer = AaveLifecycleWriter::open(&path).unwrap();
        let reset = writer
            .reset(market_id, &seed(NAME), &clear_request(&projection, None))
            .unwrap();
        drop(writer);

        assert_eq!(
            reset.clear,
            AaveResetClearOutcome::NoRecord,
            "a market with no run record owes no acknowledgement"
        );
        assert_eq!(
            reset.facts,
            AaveMarketResetFacts {
                market_activated: true,
                contract_row_present: true,
                last_update_block: Some(u64::try_from(BOOTSTRAP).unwrap()),
            },
            "the facts are read back from the transaction the reset wrote"
        );
        let contracts = reset
            .removed
            .iter()
            .find(|row| row.table == "aave_v3_contracts")
            .unwrap();
        assert_eq!(
            *contracts,
            AaveMarketPurgeCount {
                table: "aave_v3_contracts",
                rows: 1
            },
            "the plan's counts are the rows the same transaction removed"
        );
        assert_eq!(
            stored_market(&path, market_id),
            (true, Some(BOOTSTRAP), None, "cold_boot".to_string()),
            "the reset leaves the cold-boot claim a run resumes from"
        );
        assert_eq!(
            count(
                &path,
                "SELECT COUNT(*) FROM aave_v3_contracts \
                 WHERE market_id = ?1 AND name = 'POOL'",
                params![market_id]
            ),
            0,
            "the purge removed the contract row the bootstrap re-resolves"
        );
        assert_eq!(market_rows(&path), 1, "the reset never inserts a sibling");
        drop(ParticipantGuard::acquire(&path).unwrap());
    }

    #[test]
    fn reset_refuses_a_foreign_market_name_and_rolls_every_write_back() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());
        let writer = AaveLifecycleWriter::open(&path).unwrap();
        let market_id = writer.activate(&seed(NAME)).unwrap().market_id;
        let other_id = writer.activate(&seed(OTHER_NAME)).unwrap().market_id;
        populate(&path, market_id);

        let projection = market_projection(&path, market_id);
        let refused = writer
            .reset(
                market_id,
                &seed(OTHER_NAME),
                &clear_request(&projection, None),
            )
            .unwrap_err();
        drop(writer);

        assert!(
            matches!(
                &refused,
                AaveResetError::Database(DbError::Decode(message))
                    if message.contains("names another row")
            ),
            "got {refused:?}"
        );
        assert_eq!(
            stored_market(&path, market_id),
            (true, Some(WARM), None, "cold_boot".to_string()),
            "the refused re-seed rolls the purge and the rewind back"
        );
        assert_eq!(
            count(
                &path,
                "SELECT COUNT(*) FROM aave_v3_contracts \
                 WHERE market_id = ?1 AND name = 'POOL'",
                params![market_id]
            ),
            1,
            "the purged rows are back"
        );
        assert_eq!(
            market_rows(&path),
            2,
            "the refused seed inserts no third market row ({other_id} kept)"
        );
    }

    #[test]
    fn reset_acknowledges_the_record_that_declares_it_in_the_purge_transaction() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());
        let market_id = AaveLifecycleWriter::open(&path)
            .unwrap()
            .activate(&seed(NAME))
            .unwrap()
            .market_id;
        populate(&path, market_id);
        let stopped = stopped_run(&path, market_id, StopReason::ResetRequired);
        assert_eq!(
            stopped.disposition,
            TerminalDisposition::InterventionRequired
        );
        assert!(stopped.clear_ack.is_none(), "the run wrote no clear");

        let projection = market_projection(&path, market_id);
        let writer = AaveLifecycleWriter::open(&path).unwrap();
        let observed = writer.record(&projection).unwrap().expect("the record");
        assert_eq!(
            observed.record_version, stopped.record_version,
            "the observation reads the record under the reset's own hold"
        );
        let reset = writer
            .reset(
                market_id,
                &seed(NAME),
                &clear_request(&projection, Some(observed.record_version)),
            )
            .unwrap();
        drop(writer);

        assert_eq!(
            reset.clear,
            AaveResetClearOutcome::Acknowledged {
                record_version: stopped.record_version + 1,
            },
            "the reset acknowledges the version the clear produced"
        );
        assert_eq!(
            reset.facts.last_update_block,
            Some(u64::try_from(BOOTSTRAP).unwrap()),
            "the acknowledgement commits with the cold-boot rewind"
        );
        assert_eq!(
            count(
                &path,
                "SELECT COUNT(*) FROM aave_v3_contracts \
                 WHERE market_id = ?1 AND name = 'POOL'",
                params![market_id]
            ),
            0,
            "the purge committed with the acknowledgement"
        );

        let cleared = stored_record(&path, market_id);
        let acknowledgement = cleared.clear_ack.as_ref().expect("the pinned clear");
        assert_eq!(acknowledgement.record_version, cleared.record_version);
        assert_eq!(acknowledgement.reason, "aave reset");
        assert_eq!(
            acknowledgement.predecessor_run_id,
            stopped.run_id.map(RunId::get)
        );
        assert!(cleared.clear_satisfied(), "the clear admits the next run");
    }

    #[test]
    fn reset_writes_no_acknowledgement_for_a_record_declaring_another_clear() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());
        let market_id = AaveLifecycleWriter::open(&path)
            .unwrap()
            .activate(&seed(NAME))
            .unwrap()
            .market_id;
        populate(&path, market_id);
        let stopped = stopped_run(&path, market_id, StopReason::FinalizedUnsupported);

        let projection = market_projection(&path, market_id);
        let writer = AaveLifecycleWriter::open(&path).unwrap();
        let reset = writer
            .reset(
                market_id,
                &seed(NAME),
                &clear_request(&projection, Some(stopped.record_version)),
            )
            .unwrap();
        drop(writer);

        assert_eq!(
            reset.clear,
            AaveResetClearOutcome::OtherClear {
                declared: DeclaredClear::ClearUpdater,
            },
            "a reset never writes another command's acknowledgement"
        );
        assert_eq!(
            count(
                &path,
                "SELECT COUNT(*) FROM aave_v3_contracts \
                 WHERE market_id = ?1 AND name = 'POOL'",
                params![market_id]
            ),
            0,
            "the reset still purges the market"
        );
        let unchanged = stored_record(&path, market_id);
        assert_eq!(unchanged.record_version, stopped.record_version);
        assert!(unchanged.clear_ack.is_none());
        assert!(!unchanged.clear_satisfied(), "another clear is still owed");
    }

    #[test]
    fn reset_writes_no_acknowledgement_for_a_record_that_owes_no_clear() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());
        let market_id = AaveLifecycleWriter::open(&path)
            .unwrap()
            .activate(&seed(NAME))
            .unwrap()
            .market_id;
        let stopped = stopped_run(&path, market_id, StopReason::TargetComplete);

        let projection = market_projection(&path, market_id);
        let writer = AaveLifecycleWriter::open(&path).unwrap();
        let reset = writer
            .reset(
                market_id,
                &seed(NAME),
                &clear_request(&projection, Some(stopped.record_version)),
            )
            .unwrap();
        drop(writer);

        assert_eq!(
            reset.clear,
            AaveResetClearOutcome::NotBlocked {
                disposition: TerminalDisposition::Clean,
            }
        );
        let unchanged = stored_record(&path, market_id);
        assert_eq!(unchanged.record_version, stopped.record_version);
        assert!(unchanged.clear_ack.is_none());
    }

    #[test]
    fn reset_reports_a_market_with_no_record_and_writes_no_acknowledgement() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());
        let market_id = AaveLifecycleWriter::open(&path)
            .unwrap()
            .activate(&seed(NAME))
            .unwrap()
            .market_id;

        let projection = market_projection(&path, market_id);
        let writer = AaveLifecycleWriter::open(&path).unwrap();
        let reset = writer
            .reset(market_id, &seed(NAME), &clear_request(&projection, None))
            .unwrap();
        drop(writer);

        assert_eq!(reset.clear, AaveResetClearOutcome::NoRecord);
        assert_eq!(
            count(&path, "SELECT COUNT(*) FROM updater_run_registry", []),
            0,
            "a reset fabricates no record to acknowledge"
        );
    }

    #[test]
    fn a_record_that_moved_under_the_reset_rolls_the_purge_back() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());
        let market_id = AaveLifecycleWriter::open(&path)
            .unwrap()
            .activate(&seed(NAME))
            .unwrap()
            .market_id;
        populate(&path, market_id);
        let stopped = stopped_run(&path, market_id, StopReason::ResetRequired);
        let observed_version = stopped.record_version - 1;

        let projection = market_projection(&path, market_id);
        let writer = AaveLifecycleWriter::open(&path).unwrap();
        let refused = writer
            .reset(
                market_id,
                &seed(NAME),
                &clear_request(&projection, Some(observed_version)),
            )
            .unwrap_err();
        drop(writer);

        assert!(
            matches!(
                refused,
                AaveResetError::Coordination(SyncError::RecordChanged {
                    expected_version: Some(expected),
                    current_version: Some(current),
                    ..
                }) if expected == observed_version && current == stopped.record_version
            ),
            "got {refused:?}"
        );
        assert_eq!(
            stored_market(&path, market_id),
            (true, Some(WARM), None, "cold_boot".to_string()),
            "the stale clear rolls the purge and the rewind back with it"
        );
        assert_eq!(
            count(
                &path,
                "SELECT COUNT(*) FROM aave_v3_contracts \
                 WHERE market_id = ?1 AND name = 'POOL'",
                params![market_id]
            ),
            1,
            "the purged rows are back"
        );
        let unchanged = stored_record(&path, market_id);
        assert_eq!(unchanged.record_version, stopped.record_version);
        assert!(unchanged.clear_ack.is_none());
        assert!(!unchanged.clear_satisfied());
    }

    #[test]
    fn reset_refuses_a_record_from_another_database_and_rolls_the_purge_back() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());
        let market_id = AaveLifecycleWriter::open(&path)
            .unwrap()
            .activate(&seed(NAME))
            .unwrap()
            .market_id;
        populate(&path, market_id);

        let foreign_dir = TempDir::new().unwrap();
        let foreign = database(foreign_dir.path());
        let foreign_projection = market_projection(&foreign, market_id);

        let writer = AaveLifecycleWriter::open(&path).unwrap();
        let refused = writer
            .reset(
                market_id,
                &seed(NAME),
                &clear_request(&foreign_projection, None),
            )
            .unwrap_err();
        drop(writer);

        assert!(
            matches!(
                refused,
                AaveResetError::Coordination(SyncError::DatabaseMismatch { .. })
            ),
            "got {refused:?}"
        );
        assert_eq!(
            stored_market(&path, market_id),
            (true, Some(WARM), None, "cold_boot".to_string()),
            "a foreign projection rolls the purge back"
        );
    }

    #[test]
    fn reset_opens_on_a_pre_cutover_record_and_admits_the_next_run() {
        let dir = TempDir::new().unwrap();
        let path = database(dir.path());
        let market_id = AaveLifecycleWriter::open(&path)
            .unwrap()
            .activate(&seed(NAME))
            .unwrap()
            .market_id;
        populate(&path, market_id);
        let projection = market_projection(&path, market_id);
        Connection::open(&path)
            .unwrap()
            .execute(
                "INSERT INTO updater_run_registry (projection_key, database_identity, run_id, \
                 writer_epoch, process_id, mode, lifecycle, stop_reason, cursor, cursor_origin, \
                 disposition, record_origin, record_version) \
                 VALUES (?1, ?2, 7, 1, 4242, 'backfill', 'stopped', 'target_complete', ?3, \
                 'forward', 'clean', 'run_owned', 3)",
                params![projection.key(), path.display().to_string(), WARM],
            )
            .unwrap();

        let writer = AaveLifecycleWriter::open(&path).unwrap();
        let recorded = writer
            .record(&projection)
            .unwrap()
            .expect("the historical record reads");
        assert_eq!(
            recorded.mode.as_ref().map(RecordedMode::as_str),
            Some("backfill")
        );
        let reset = writer
            .reset(
                market_id,
                &seed(NAME),
                &clear_request(&projection, Some(recorded.record_version)),
            )
            .unwrap();
        drop(writer);
        assert_eq!(
            reset.clear,
            AaveResetClearOutcome::HistoricalCleared { record_version: 4 },
            "a reset acknowledges a record no run can advance under"
        );

        let guard =
            ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection)).unwrap();
        let mut connection = Connection::open(&path).unwrap();
        RunRegistry::new(&path)
            .unwrap()
            .start(
                &mut connection,
                &guard,
                RunStart {
                    mode: Mode::Continuous,
                    target_spec: Some("finalized".to_string()),
                    family: Some("aave".to_string()),
                    pending_action_resolved: false,
                    now_ms: 4_000,
                },
            )
            .expect("the disaster door admits the next run");
    }
}
