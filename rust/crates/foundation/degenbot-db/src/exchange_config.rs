//! The exchange and pool-manager configuration writer: one participant-guarded
//! capability over the rows that decide whether a pool projection can run.
//!
//! Configuration writes are not projection writes. They create the `exchanges`
//! row a pool-exchange scope names, flip its `active` flag, and register a V4
//! `pool_managers` row — none of them moves a cursor position, starts a run, or
//! records lifecycle. They are not casual either: an exchange row's
//! `(last_update_block, cursor_origin)` pair is legacy metadata for the retiring
//! forward follower, not the coordinator resume claim (per-pool cursors are)
//! [`crate::sync::pool_chunk`] validates every chunk against, so the writer
//! that creates and activates an exchange decides whether its projection can
//! resume at all.
//!
//! [`ExchangeConfigWriter`] is that capability. It holds one write-capable
//! [`DegenbotDb`] and one [`ParticipantGuard`] (the ADR-112 D9 shared hold)
//! for its lifetime: exclusive maintenance is refused while it lives, it is
//! refused while maintenance is exclusive, and readers and other shared
//! participants coexist with it. It owns both and hands out neither; each
//! operation runs in one transaction, and no observation is involved — a
//! configuration write facts about a deployment, not about a chain height.
//!
//! # The activation cursor state machine
//!
//! Activation (`active = true`) is the moment an exchange becomes eligible for
//! a backfill run, so it must leave a cursor that run can continue from and must
//! never invent one. The stored pair decides:
//!
//! | stored `(last_update_block, cursor_origin)` | activation |
//! | --- | --- |
//! | `(NULL, NULL)` — a legacy unwritten row | stamps `cold_boot` |
//! | `(NULL, cold_boot)` — a bootstrap start | accepted unchanged |
//! | `(marker, forward)` — exact forward progress | accepted unchanged |
//! | `(marker, continuous)` — the resume state every unified run writes | accepted unchanged |
//! | `(marker, NULL)`, `(NULL, forward)`, `(NULL, continuous)`, `(marker, cold_boot)` | [`DbError::CursorResetRequired`] |
//! | `unknown`, any other origin | [`DbError::CursorResetRequired`] |
//!
//! The refusal is the point. A stamped marker with no completeness claim, or a
//! claim that contradicts its marker, is ambiguous progress: repairing it in
//! either direction would guess whether rows were written, and erasing the
//! marker would silently re-scan a processed range. Only an administrative reset
//! resolves it, and deactivation changes `active` alone — it preserves every
//! cursor, including an ambiguous one left for that reset.
//!
//! An absent `cursor_origin` is the schema's own spelling of `unknown`: the pool
//! backfill reads a `NULL` origin as `CursorOrigin::Unknown`
//! ([`crate::sync::pool_chunk`]), so a row carrying a marker with no origin is
//! ambiguous rather than bootstrappable, and only a row that claimed nothing at
//! all is repairable.
//!
//! # Where the primitives live
//!
//! The get-or-create, the flag write, and the manager upsert have exactly two
//! doors. Production — file-backed, one process writing rows another reads —
//! goes through [`ExchangeConfigWriter`], including the atomic
//! [`activate`](Self::activate) / [`deactivate_named`](Self::deactivate_named)
//! compositions. A fixture — in-memory or `sql-ledger` — reaches the same
//! primitive bodies through
//! [`FixtureDb`](crate::fixture::FixtureDb), which exists only in this crate's
//! tests and the `sql-ledger` lane, so no production build carries a raw
//! configuration door. The `_on_conn` statements below are the shared
//! implementation detail every door delegates to: one behavior, one SQL, one
//! place to correct it.
//!
//! # The fixture-only Forward seed
//!
//! A recorded pool capture starts from an exchange that already states an exact
//! `Forward` position, which activation alone cannot express: the activation
//! state machine either accepts a stored claim or stamps `cold_boot`, and a
//! fixture recording needs the third choice — state the claim. That composition
//! is [`ExchangeConfigWriter::seed_forward_pool`], compiled ONLY under the
//! `sql-ledger` fixture lane (default OFF), in ONE transaction over the
//! get-or-create, the claim, and a read-back of the stored triple, so no
//! production build carries a door that invents a resume position.

use std::fmt;
use std::path::{Path, PathBuf};

use alloy::primitives::Address;
use rusqlite::{params, Connection, OptionalExtension};

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::maintenance::ParticipantGuard;
use crate::migrate::SchemaState;
use crate::ops::canonical_database_path;
use crate::rows::{ExchangeRow, PoolManagerRow};
use crate::sync::lifecycle::CursorOrigin;

/// The stored resume claim of one exchange row: its numeric marker and its
/// completeness origin, each as stored (an absent origin is an absent claim).
const EXCHANGE_CURSOR_READ: &str =
    "SELECT last_update_block, cursor_origin FROM exchanges WHERE id = ?1";

/// Activation of an exchange that has never claimed a position: the flag and the
/// bootstrap origin land together.
const EXCHANGE_ACTIVATE_COLD_BOOT: &str =
    "UPDATE exchanges SET active = 1, cursor_origin = ?2 WHERE id = ?1";

/// Activation of an exchange whose stored cursor already resumes: the flag moves
/// and the cursor is left exactly as it was.
const EXCHANGE_SET_ACTIVE: &str = "UPDATE exchanges SET active = ?2 WHERE id = ?1";

/// The fixture-only exact `Forward` claim: the flag, the height, and the
/// completeness origin land in one statement, so a seed states a position the
/// activation state machine can only accept or refuse.
#[cfg(feature = "sql-ledger")]
const EXCHANGE_CLAIM_FORWARD: &str =
    "UPDATE exchanges SET active = 1, last_update_block = ?2, cursor_origin = 'forward' \
     WHERE id = ?1";

/// The triple that claim wrote, read back so the seed proves what it stated.
#[cfg(feature = "sql-ledger")]
const EXCHANGE_STORED_CLAIM: &str =
    "SELECT active, last_update_block, cursor_origin FROM exchanges WHERE id = ?1";

/// The V4 `pool_managers` row an exchange carries: the singleton's own
/// addresses, not a CREATE2 factory pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolManagerRegistration {
    /// The DB `pool_managers.address` (the V4 `PoolManager`).
    pub address: Address,
    /// The DB `pool_managers.state_view`.
    pub state_view: Address,
}

/// The identity and V4 manager one activation states.
///
/// Every field is the deployment's own fact, stated by the caller's registry;
/// this capability reads no registry and infers no address.
#[derive(Clone, Copy, Debug)]
pub struct ExchangeActivationSeed<'a> {
    /// The chain the exchange belongs to.
    pub chain_id: i64,
    /// The DEX name slug stored in `exchanges.name`.
    pub name: &'a str,
    /// The DB `exchanges.factory` value.
    pub factory: Address,
    /// The DB `exchanges.deployer` value (`None` = factory).
    pub deployer: Option<Address>,
    /// The V4 `pool_managers` row to register alongside the activation.
    pub pool_manager: Option<PoolManagerRegistration>,
}

/// What one activation found and did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExchangeActivation {
    /// The `exchanges.id` the activation resolved.
    pub exchange_id: i64,
    /// `true` when the row was already active and nothing was written.
    pub already_active: bool,
}

/// What one named deactivation found and did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExchangeDeactivation {
    /// No `exchanges` row on this chain carries the name; nothing was written.
    NoEntry,
    /// The row was already inactive; the flag did not move.
    AlreadyInactive {
        /// The `exchanges.id` the name resolved to.
        exchange_id: i64,
    },
    /// The row's `active` flag was cleared.
    Deactivated {
        /// The `exchanges.id` the name resolved to.
        exchange_id: i64,
    },
}

/// The configuration write capability: one write-capable handle plus the
/// database's shared maintenance participation for its whole lifetime.
///
/// See this module's documentation for the activation state machine the
/// capability enforces; the type is the boundary, not a convention.
pub struct ExchangeConfigWriter {
    handle: DegenbotDb,
    database: PathBuf,
    _participation: ParticipantGuard,
}

impl ExchangeConfigWriter {
    /// Open the configuration capability over `path`.
    ///
    /// A legacy file is healed under the maintenance fence BEFORE the shared
    /// participation hold is taken, so the capability's head-shaped writes only
    /// ever meet a healed file; the hold is taken before any capability write,
    /// and lives exactly as long as the capability does.
    ///
    /// The capability is file-backed by definition: the configuration it writes
    /// is read by another process, so an in-memory target is refused rather than
    /// handed a private database no one else can observe.
    ///
    /// # Errors
    ///
    /// [`DbError::MaintenanceHeld`] when exclusive maintenance holds the
    /// database's fence, [`DbError::Io`] when the fence or the file cannot be
    /// opened (including the in-memory refusal), [`DbError::Sqlite`] on a
    /// PRAGMA/DDL failure, and [`DbError::UnrecognizedSchema`] /
    /// [`DbError::MigrationRequired`] / [`DbError::SchemaAhead`] for a file this
    /// binary will not write.
    pub fn open(path: &Path) -> Result<Self, DbError> {
        if path == Path::new(crate::maintenance::MaintenanceGuard::IN_MEMORY) {
            return Err(DbError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "an exchange configuration writer needs a file-backed database: the rows it \
                 writes are read by another process",
            )));
        }
        let database = canonical_database_path(path)?;
        let (probe, state) = DegenbotDb::open(&database)?;
        drop(probe);
        if matches!(state, SchemaState::LegacyAlembic) {
            let (healed, _state) = DegenbotDb::open_with(&database, true, false)?;
            drop(healed);
        }
        let participation = ParticipantGuard::acquire(&database)?;
        let (handle, _state) = DegenbotDb::open_for_writes(&database)?;
        Ok(Self {
            handle,
            database,
            _participation: participation,
        })
    }

    /// The canonical database this capability writes: a write through it reaches
    /// that file and no other.
    #[must_use]
    pub fn database(&self) -> &Path {
        &self.database
    }

    /// Get-or-create an `exchanges` row by `(chain_id, name)`.
    ///
    /// A new row is written `active = false`, `last_update_block = NULL`, and
    /// `cursor_origin = 'cold_boot'`: an exchange that has processed nothing
    /// claims no position, and the first chunk continues from block 1 through the
    /// bootstrap origin instead of needing a reset. An existing row is returned
    /// untouched — `active` and the stored cursor both belong to activation.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure, or [`DbError::Decode`] when the
    /// stored row does not decode.
    pub fn upsert_exchange(
        &self,
        chain_id: i64,
        name: &str,
        factory: Address,
        deployer: Option<Address>,
    ) -> Result<ExchangeRow, DbError> {
        let mut connection = self.handle.lock();
        let transaction = connection.transaction()?;
        let row =
            DegenbotDb::upsert_exchange_on_conn(&transaction, chain_id, name, factory, deployer)?;
        transaction.commit()?;
        Ok(row)
    }

    /// Upsert a `pool_managers` row by `(address, chain)`.
    ///
    /// `exchange_id` must name an exchange on `chain`: a manager row is the
    /// V4 family's per-chain singleton, and one that named an exchange on another
    /// chain would join pools across chains. Validation runs before the row is
    /// written, in the same transaction.
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] when `exchange_id` names no exchange,
    /// [`DbError::ExchangeChainMismatch`] when it names one on another chain
    /// (neither writes a manager row), or [`DbError::Sqlite`] on a query
    /// failure.
    pub fn upsert_pool_manager(
        &self,
        address: Address,
        chain: i64,
        kind: &str,
        state_view: Option<Address>,
        exchange_id: i64,
    ) -> Result<PoolManagerRow, DbError> {
        let mut connection = self.handle.lock();
        let transaction = connection.transaction()?;
        let row = DegenbotDb::upsert_pool_manager_on_conn(
            &transaction,
            address,
            chain,
            kind,
            state_view,
            exchange_id,
        )?;
        transaction.commit()?;
        Ok(row)
    }

    /// Get-or-create the exchange `seed` names, activate it, and register its
    /// V4 `pool_managers` row — ONE transaction over all three.
    ///
    /// The get-or-create writes `active = false` with a `cold_boot` origin, the
    /// activation then runs the cursor state machine (see this module's
    /// documentation), and the manager row lands beside it. An already active
    /// row writes nothing and reports `already_active`: the manager row belongs
    /// to the activation, and a re-stated activation is not one.
    ///
    /// All three effects are one operator action, so they are one transaction: a
    /// refused activation or an unregisterable manager row leaves no active
    /// exchange behind, which is the state a pool projection would otherwise
    /// resume from.
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] when the activation's row cannot be re-read,
    /// [`DbError::CursorResetRequired`] when activation finds ambiguous or
    /// inconsistent stored progress, [`DbError::ExchangeChainMismatch`] when the
    /// manager row disagrees about its exchange's chain, [`DbError::Decode`] when
    /// a stored row does not decode, and [`DbError::Sqlite`] on a query failure.
    /// Nothing is written on any of them.
    pub fn activate(
        &self,
        seed: &ExchangeActivationSeed<'_>,
    ) -> Result<ExchangeActivation, DbError> {
        let mut connection = self.handle.lock();
        let transaction = connection.transaction()?;
        let row = DegenbotDb::upsert_exchange_on_conn(
            &transaction,
            seed.chain_id,
            seed.name,
            seed.factory,
            seed.deployer,
        )?;
        if row.active {
            transaction.commit()?;
            return Ok(ExchangeActivation {
                exchange_id: row.id,
                already_active: true,
            });
        }
        DegenbotDb::set_exchange_active_on_conn(&transaction, row.id, true)?;
        if let Some(manager) = seed.pool_manager {
            DegenbotDb::upsert_pool_manager_on_conn(
                &transaction,
                manager.address,
                seed.chain_id,
                seed.name,
                Some(manager.state_view),
                row.id,
            )?;
        }
        transaction.commit()?;
        Ok(ExchangeActivation {
            exchange_id: row.id,
            already_active: false,
        })
    }

    /// Clear the `active` flag of this chain's exchange stored under `name`, in
    /// ONE transaction over the read that decides and the write that flips.
    ///
    /// A name this chain does not hold, and a row that is already inactive, both
    /// write nothing; each is reported as itself, because an operator who
    /// deactivates a never-registered pair must see the difference. Deactivation
    /// moves the flag alone and preserves every stored cursor, including an
    /// ambiguous one left for an administrative reset.
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] when the resolved row cannot be re-read,
    /// [`DbError::Decode`] when a stored row does not decode, and
    /// [`DbError::Sqlite`] on a query failure.
    pub fn deactivate_named(
        &self,
        chain_id: i64,
        name: &str,
    ) -> Result<ExchangeDeactivation, DbError> {
        let mut connection = self.handle.lock();
        let transaction = connection.transaction()?;
        let outcome =
            match DegenbotDb::fetch_exchange_by_name_on_conn(&transaction, chain_id, name)? {
                None => ExchangeDeactivation::NoEntry,
                Some(row) if !row.active => ExchangeDeactivation::AlreadyInactive {
                    exchange_id: row.id,
                },
                Some(row) => {
                    DegenbotDb::set_exchange_active_on_conn(&transaction, row.id, false)?;
                    ExchangeDeactivation::Deactivated {
                        exchange_id: row.id,
                    }
                }
            };
        transaction.commit()?;
        Ok(outcome)
    }
}

#[cfg(feature = "sql-ledger")]
impl ExchangeConfigWriter {
    /// Create-or-reuse the exchange a recorded pool capture names and state its
    /// exact `Forward` claim, in ONE transaction.
    ///
    /// The claim is written and then read back, so a fixture seed proves the
    /// stored `(height, forward, active)` triple instead of assuming it. Returns
    /// the `exchanges` id every pool row of the run resolves through.
    ///
    /// # Errors
    ///
    /// [`DbError::Io`] when the claim's height is not a storable block number
    /// (nothing is written), [`DbError::MissingRow`] when the claimed exchange row
    /// cannot be re-read, [`DbError::Decode`] when the stored triple is not the
    /// one claimed, and [`DbError::Sqlite`] on a query failure.
    pub fn seed_forward_pool(&self, fixture: &PoolForwardFixture<'_>) -> Result<i64, DbError> {
        let height =
            crate::integer_column::integer_column(fixture.cursor_height).map_err(|_| {
                DbError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "the fixture Forward claim's height {} is not a storable block number",
                        fixture.cursor_height
                    ),
                ))
            })?;
        let mut connection = self.handle.lock();
        let transaction = connection.transaction()?;
        let row = DegenbotDb::upsert_exchange_on_conn(
            &transaction,
            fixture.chain_id,
            fixture.name,
            fixture.factory,
            fixture.deployer,
        )?;
        let claimed = transaction.execute(EXCHANGE_CLAIM_FORWARD, params![row.id, height])?;
        if claimed != 1 {
            return Err(DbError::MissingRow(format!(
                "exchange id {} took no Forward claim ({claimed} rows)",
                row.id
            )));
        }
        let stored: Option<(bool, Option<i64>, Option<String>)> = transaction
            .query_row(EXCHANGE_STORED_CLAIM, params![row.id], |stored| {
                Ok((stored.get(0)?, stored.get(1)?, stored.get(2)?))
            })
            .optional()?;
        match stored {
            Some((true, Some(stored_height), Some(origin)))
                if stored_height == height && origin == CursorOrigin::Forward.as_str() => {}
            other => {
                return Err(DbError::Decode(format!(
                    "exchange id {} stores {other:?} instead of the claimed Forward triple \
                     ({height}, forward, active)",
                    row.id
                )));
            }
        }
        transaction.commit()?;
        Ok(row.id)
    }
}

/// The fixture-only pool seed: the exchange a recorded pool capture runs
/// against, and the exact `Forward` position its first chunk resumes after.
///
/// `exchanges` carries the height and the completeness origin but no terminal
/// hash (see [`crate::schema::SCHEMA_HEAD`]), so the claim this value states is
/// the `(height, forward)` pair on `chain_id` — the same pair
/// [`crate::sync::pool_chunk`] resumes from.
#[cfg(feature = "sql-ledger")]
#[derive(Clone, Copy, Debug)]
pub struct PoolForwardFixture<'a> {
    /// The chain the exchange belongs to.
    pub chain_id: i64,
    /// The exchange name (`uniswap_v3` for the committed pool captures).
    pub name: &'a str,
    /// The exchange's factory address.
    pub factory: Address,
    /// The factory's deployer, when the family has one.
    pub deployer: Option<Address>,
    /// The block the recorded run's first chunk resumes AFTER.
    pub cursor_height: u64,
}

/// What activation must do to leave an exchange's stored cursor resumable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Activation {
    /// The stored pair already claims a resumable start; leave it alone.
    Keep,
    /// Nothing was ever claimed; stamp the bootstrap origin beside the flag.
    StampColdBoot,
}

/// The stored progress activation cannot accept: only an administrative reset
/// resolves it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResetRequired {
    marker: Option<i64>,
    origin: Option<String>,
}

impl ResetRequired {
    fn of(marker: Option<i64>, origin: Option<&str>) -> Self {
        Self {
            marker,
            origin: origin.map(str::to_owned),
        }
    }
}

impl fmt::Display for ResetRequired {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let marker = self
            .marker
            .map_or_else(|| "NULL".to_owned(), |marker| marker.to_string());
        let origin = self
            .origin
            .as_deref()
            .map_or_else(|| "NULL".to_owned(), |origin| format!("{origin:?}"));
        write!(
            formatter,
            "last_update_block={marker} cursor_origin={origin}"
        )
    }
}

/// Decide what activation does to a stored `(marker, origin)` pair.
///
/// This is the whole state machine in this module's documentation and its single
/// decision point, so every stored shape — including the ones the schema cannot
/// hold today — is decided without a database.
fn activation(marker: Option<i64>, origin: Option<&str>) -> Result<Activation, ResetRequired> {
    let Some(stored) = origin else {
        return match marker {
            None => Ok(Activation::StampColdBoot),
            Some(_) => Err(ResetRequired::of(marker, None)),
        };
    };
    let parsed =
        CursorOrigin::parse(stored).map_err(|_| ResetRequired::of(marker, Some(stored)))?;
    match (parsed, marker) {
        (CursorOrigin::ColdBoot, None)
        | (CursorOrigin::Forward | CursorOrigin::Continuous, Some(_)) => Ok(Activation::Keep),
        _ => Err(ResetRequired::of(marker, Some(stored))),
    }
}

impl DegenbotDb {
    /// The get-or-create statements on a borrowed connection: the body
    /// [`ExchangeConfigWriter::upsert_exchange`],
    /// [`ExchangeConfigWriter::activate`], and the fixture lane's primitive all
    /// run inside their own transaction.
    ///
    /// A row that already exists is returned **unchanged**, including its
    /// `active` flag and stored cursor: flipping `active` belongs to the
    /// activation body below. A new row is written `active = false`,
    /// `last_update_block = NULL`, `cursor_origin = 'cold_boot'`.
    ///
    /// `exchanges` has no unique index on `(chain_id, name)` (see
    /// [`crate::schema::SCHEMA_HEAD`]), so this uses the explicit
    /// `SELECT … WHERE chain_id, name` → `INSERT` dedup rather than
    /// `INSERT … ON CONFLICT`.
    pub(crate) fn upsert_exchange_on_conn(
        connection: &Connection,
        chain_id: i64,
        name: &str,
        factory: Address,
        deployer: Option<Address>,
    ) -> Result<ExchangeRow, DbError> {
        let existing = connection
            .query_row(
                "SELECT id, chain_id, name, active, last_update_block, factory, deployer \
                 FROM exchanges WHERE chain_id = ?1 AND name = ?2",
                params![chain_id, name],
                |row| ExchangeRow::from_row(row).map_err(rusqlite::Error::from),
            )
            .optional()?;
        match existing {
            Some(row) => Ok(row),
            None => insert_exchange(connection, chain_id, name, factory, deployer),
        }
    }

    /// The stored-cursor read and the flag write on a borrowed connection: the
    /// one activation body [`ExchangeConfigWriter::activate`],
    /// [`ExchangeConfigWriter::deactivate_named`], and the fixture lane's
    /// primitive all run inside their own transaction.
    ///
    /// Activation leaves the row resumable or refuses; it never resets a cursor
    /// it cannot prove. Deactivation only clears the flag.
    pub(crate) fn set_exchange_active_on_conn(
        connection: &Connection,
        exchange_id: i64,
        active: bool,
    ) -> Result<(), DbError> {
        let decision = if active {
            Some(activation_decision(connection, exchange_id)?)
        } else {
            None
        };
        let written = match decision {
            Some(Activation::StampColdBoot) => connection.execute(
                EXCHANGE_ACTIVATE_COLD_BOOT,
                params![exchange_id, CursorOrigin::ColdBoot.as_str()],
            )?,
            Some(Activation::Keep) => {
                connection.execute(EXCHANGE_SET_ACTIVE, params![exchange_id, true])?
            }
            None => connection.execute(EXCHANGE_SET_ACTIVE, params![exchange_id, false])?,
        };
        if written == 0 {
            return Err(missing_exchange(exchange_id));
        }
        Ok(())
    }

    /// The manager upsert statements on a borrowed connection: the body
    /// [`ExchangeConfigWriter::upsert_pool_manager`],
    /// [`ExchangeConfigWriter::activate`], and the fixture lane's primitive all
    /// run inside their own transaction.
    ///
    /// `pool_managers` has the `ix_pool_manager_address_chain` unique index on
    /// `(address, chain)` (see [`crate::schema::SCHEMA_HEAD`]), so this is an
    /// `INSERT … ON CONFLICT(address, chain) DO UPDATE …` upsert: idempotent,
    /// keeping the same `id` while `kind` / `state_view` / `exchange_id`
    /// follow the caller. `exchange_id` must name an exchange on `chain`
    /// ([`DbError::MissingRow`] / [`DbError::ExchangeChainMismatch`] refuse
    /// before the write).
    pub(crate) fn upsert_pool_manager_on_conn(
        connection: &Connection,
        address: Address,
        chain: i64,
        kind: &str,
        state_view: Option<Address>,
        exchange_id: i64,
    ) -> Result<PoolManagerRow, DbError> {
        validate_manager_exchange(connection, address, chain, exchange_id)?;
        write_pool_manager(connection, address, chain, kind, state_view, exchange_id)
    }
}

/// The activation decision for one stored exchange row, as its transaction reads
/// it: the missing row is a [`DbError::MissingRow`], and unrepairable stored
/// progress is a [`DbError::CursorResetRequired`].
fn activation_decision(connection: &Connection, exchange_id: i64) -> Result<Activation, DbError> {
    let stored = connection
        .query_row(EXCHANGE_CURSOR_READ, params![exchange_id], |row| {
            Ok((
                row.get::<_, Option<i64>>(0)?,
                row.get::<_, Option<String>>(1)?,
            ))
        })
        .optional()?;
    let Some((marker, origin)) = stored else {
        return Err(missing_exchange(exchange_id));
    };
    activation(marker, origin.as_deref()).map_err(|refused| DbError::CursorResetRequired {
        exchange_id,
        state: refused.to_string(),
    })
}

fn missing_exchange(exchange_id: i64) -> DbError {
    DbError::MissingRow(format!("exchange id {exchange_id} not found"))
}

fn insert_exchange(
    connection: &Connection,
    chain_id: i64,
    name: &str,
    factory: Address,
    deployer: Option<Address>,
) -> Result<ExchangeRow, DbError> {
    let mut statement = connection.prepare(
        "INSERT INTO exchanges (chain_id, name, active, last_update_block, factory, deployer, \
         cursor_origin) VALUES (?1, ?2, 0, NULL, ?3, ?4, ?5) \
         RETURNING id, chain_id, name, active, last_update_block, factory, deployer",
    )?;
    let mut rows = statement.query(params![
        chain_id,
        name,
        factory.to_checksum(None),
        deployer.map(|address| address.to_checksum(None)),
        CursorOrigin::ColdBoot.as_str(),
    ])?;
    let row = rows
        .next()?
        .ok_or_else(|| DbError::Sqlite(rusqlite::Error::QueryReturnedNoRows))?;
    ExchangeRow::from_row(row)
}

/// Refuse a manager row whose exchange is missing or lives on another chain.
fn validate_manager_exchange(
    connection: &Connection,
    address: Address,
    chain: i64,
    exchange_id: i64,
) -> Result<(), DbError> {
    let exchange_chain = connection
        .query_row(
            "SELECT chain_id FROM exchanges WHERE id = ?1",
            params![exchange_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    match exchange_chain {
        None => Err(missing_exchange(exchange_id)),
        Some(found) if found != chain => Err(DbError::ExchangeChainMismatch {
            address: address.to_checksum(None),
            chain,
            exchange_id,
            exchange_chain: found,
        }),
        Some(_) => Ok(()),
    }
}

fn write_pool_manager(
    connection: &Connection,
    address: Address,
    chain: i64,
    kind: &str,
    state_view: Option<Address>,
    exchange_id: i64,
) -> Result<PoolManagerRow, DbError> {
    let mut statement = connection.prepare(
        "INSERT INTO pool_managers (address, chain, kind, state_view, exchange_id) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(address, chain) DO UPDATE SET \
           kind = excluded.kind, \
           state_view = excluded.state_view, \
           exchange_id = excluded.exchange_id \
         RETURNING id, address, chain, kind, state_view, exchange_id",
    )?;
    let mut rows = statement.query(params![
        address.to_checksum(None),
        chain,
        kind,
        state_view.map(|address| address.to_checksum(None)),
        exchange_id,
    ])?;
    let row = rows
        .next()?
        .ok_or_else(|| DbError::Sqlite(rusqlite::Error::QueryReturnedNoRows))?;
    PoolManagerRow::from_row(row)
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::fixture::FixtureDb;
    use crate::migrate::SchemaState;
    use alloy::primitives::address;

    const FACTORY: Address = address!("0x1F98431c8aD98523631AE4a59f267346ea31F984");
    const DEPLOYER: Address = address!("0x02276A281287Fd86c88DD4a0B5F62Fde4Be243C6");
    const MANAGER: Address = address!("0x00000000000444F6DC9C6A6Fc78Fa31c6a7C8e1d");
    const STATE_VIEW: Address = address!("0x49aab6879414105c7D7C09d2Cb01414e2e9dE828");

    /// The fixture lane's primitive doors exercise the shared bodies an
    /// activation runs: an in-memory fixture is the one shape the file-backed
    /// [`ExchangeConfigWriter`] cannot open.
    fn write_db() -> FixtureDb {
        let (db, state) = FixtureDb::open_in_memory_for_writes().unwrap();
        assert!(matches!(state, SchemaState::FreshStandalone { .. }));
        db
    }

    /// The stored resume claim, read outside the capability so the assertions
    /// state what the database holds rather than what a row type omits.
    fn stored_cursor(db: &DegenbotDb, exchange_id: i64) -> (Option<i64>, Option<String>) {
        let conn = db.lock();
        conn.query_row(EXCHANGE_CURSOR_READ, params![exchange_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap()
    }

    /// Write a stored claim directly — the shape a pre-cutover or foreign row
    /// carries, which no configuration door can produce.
    fn store_cursor(db: &DegenbotDb, exchange_id: i64, marker: Option<i64>, origin: Option<&str>) {
        let conn = db.lock();
        conn.execute(
            "UPDATE exchanges SET last_update_block = ?2, cursor_origin = ?3 WHERE id = ?1",
            params![exchange_id, marker, origin],
        )
        .unwrap();
    }

    fn active(db: &DegenbotDb, exchange_id: i64) -> bool {
        let conn = db.lock();
        conn.query_row(
            "SELECT active FROM exchanges WHERE id = ?1",
            params![exchange_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn manager_rows(db: &DegenbotDb) -> i64 {
        let conn = db.lock();
        conn.query_row("SELECT COUNT(*) FROM pool_managers", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn a_new_exchange_is_born_resumable() {
        let db = write_db();
        let row = db
            .upsert_exchange(8453, "uniswap_v3", FACTORY, Some(DEPLOYER))
            .unwrap();

        assert_eq!(row.chain_id, 8453);
        assert_eq!(row.name, "uniswap_v3");
        assert!(!row.active, "a configuration row starts inactive");
        assert_eq!(row.last_update_block, None);
        assert_eq!(row.factory, FACTORY);
        assert_eq!(row.deployer, Some(DEPLOYER));
        assert_eq!(
            stored_cursor(&db, row.id),
            (None, Some("cold_boot".to_string())),
            "a row that processed nothing claims the bootstrap origin",
        );
    }

    #[test]
    fn an_existing_exchange_is_returned_with_its_cursor_untouched() {
        let db = write_db();
        let first = db
            .upsert_exchange(8453, "uniswap_v3", FACTORY, Some(DEPLOYER))
            .unwrap();
        store_cursor(&db, first.id, Some(100), Some("forward"));

        let second = db
            .upsert_exchange(
                8453,
                "uniswap_v3",
                address!("0x0000000000000000000000000000000000000001"),
                None,
            )
            .unwrap();

        assert_eq!(second.id, first.id);
        assert_eq!(
            second.factory, FACTORY,
            "the deployed factory is not re-stated"
        );
        assert_eq!(second.deployer, Some(DEPLOYER));
        assert_eq!(
            stored_cursor(&db, first.id),
            (Some(100), Some("forward".to_string())),
            "get-or-create never rewrites progress",
        );
    }

    #[test]
    fn the_factory_and_deployer_are_stored_checksummed() {
        let db = write_db();
        let row = db.upsert_exchange(1, "uniswap_v2", FACTORY, None).unwrap();
        let conn = db.lock();
        let (factory, deployer): (String, Option<String>) = conn
            .query_row(
                "SELECT factory, deployer FROM exchanges WHERE id = ?1",
                params![row.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(factory, FACTORY.to_checksum(None));
        assert_eq!(deployer, None);
    }

    #[test]
    fn activation_accepts_the_bootstrap_start_untouched() {
        let db = write_db();
        let row = db.upsert_exchange(1, "uniswap_v3", FACTORY, None).unwrap();

        db.set_exchange_active(row.id, true).unwrap();

        assert!(active(&db, row.id));
        assert_eq!(
            stored_cursor(&db, row.id),
            (None, Some("cold_boot".to_string())),
        );
    }

    #[test]
    fn activation_keeps_exact_forward_progress() {
        let db = write_db();
        let row = db.upsert_exchange(1, "uniswap_v3", FACTORY, None).unwrap();
        store_cursor(&db, row.id, Some(19_000_000), Some("forward"));

        db.set_exchange_active(row.id, true).unwrap();

        assert!(active(&db, row.id));
        assert_eq!(
            stored_cursor(&db, row.id),
            (Some(19_000_000), Some("forward".to_string())),
            "activation never erases a position it can resume",
        );
    }

    #[test]
    fn activation_keeps_the_continuous_resume_state_a_unified_run_writes() {
        let db = write_db();
        let row = db.upsert_exchange(1, "uniswap_v3", FACTORY, None).unwrap();
        store_cursor(&db, row.id, Some(19_000_000), Some("continuous"));

        db.set_exchange_active(row.id, true).unwrap();

        assert!(active(&db, row.id));
        assert_eq!(
            stored_cursor(&db, row.id),
            (Some(19_000_000), Some("continuous".to_string())),
            "the origin the run's own chunk wrote is a claim activation can resume",
        );
    }

    #[test]
    fn activation_makes_a_never_written_row_resumable() {
        let db = write_db();
        let row = db.upsert_exchange(1, "uniswap_v3", FACTORY, None).unwrap();
        store_cursor(&db, row.id, None, None);

        db.set_exchange_active(row.id, true).unwrap();

        assert!(active(&db, row.id));
        assert_eq!(
            stored_cursor(&db, row.id),
            (None, Some("cold_boot".to_string())),
            "the one repairable state is a row that claimed nothing at all",
        );
    }

    #[test]
    fn activation_refuses_ambiguous_or_inconsistent_progress_without_writing() {
        for (marker, origin) in [
            (Some(100), None),
            (None, Some("forward")),
            (Some(100), Some("cold_boot")),
        ] {
            let db = write_db();
            let row = db.upsert_exchange(1, "uniswap_v3", FACTORY, None).unwrap();
            store_cursor(&db, row.id, marker, origin);

            let error = db.set_exchange_active(row.id, true).unwrap_err();

            assert!(
                matches!(
                    error,
                    DbError::CursorResetRequired { exchange_id, .. } if exchange_id == row.id
                ),
                "expected CursorResetRequired for {marker:?}/{origin:?}, got {error:?}",
            );
            assert!(!active(&db, row.id), "a refused activation writes nothing");
            assert_eq!(
                stored_cursor(&db, row.id),
                (marker, origin.map(str::to_owned)),
                "a refused activation never touches the cursor",
            );
        }
    }

    #[test]
    fn deactivation_preserves_an_ambiguous_cursor_for_the_reset() {
        let db = write_db();
        let row = db.upsert_exchange(1, "uniswap_v3", FACTORY, None).unwrap();
        store_cursor(&db, row.id, Some(100), None);

        db.set_exchange_active(row.id, false).unwrap();

        assert!(!active(&db, row.id));
        assert_eq!(
            stored_cursor(&db, row.id),
            (Some(100), None),
            "deactivation moves the flag alone: the ambiguity stays for the operator",
        );
    }

    #[test]
    fn a_missing_exchange_id_is_a_missing_row_for_both_directions() {
        let db = write_db();
        for active in [true, false] {
            let error = db.set_exchange_active(9999, active).unwrap_err();
            assert!(
                matches!(error, DbError::MissingRow(ref message) if message.contains("9999")),
                "expected MissingRow, got {error:?}",
            );
        }
    }

    #[test]
    fn the_activation_machine_decides_every_stored_shape() {
        assert_eq!(activation(None, None), Ok(Activation::StampColdBoot));
        assert_eq!(activation(None, Some("cold_boot")), Ok(Activation::Keep),);
        assert_eq!(
            activation(Some(1_000), Some("forward")),
            Ok(Activation::Keep),
        );
        assert_eq!(
            activation(Some(1_000), Some("continuous")),
            Ok(Activation::Keep),
        );
        for (marker, origin) in [
            (Some(1_000), None),
            (None, Some("forward")),
            (Some(1_000), Some("cold_boot")),
            (None, Some("continuous")),
            (None, Some("unknown")),
            (Some(1_000), Some("unknown")),
            (Some(1_000), Some("forwardish")),
        ] {
            assert!(
                matches!(activation(marker, origin), Err(ResetRequired { .. })),
                "{marker:?}/{origin:?} must require a reset",
            );
        }
    }

    #[test]
    fn a_pool_manager_requires_an_exchange_on_its_own_chain() {
        let db = write_db();
        let elsewhere = db.upsert_exchange(1, "uniswap_v4", FACTORY, None).unwrap();

        let error = db
            .upsert_pool_manager(MANAGER, 8453, "uniswap_v4", Some(STATE_VIEW), elsewhere.id)
            .unwrap_err();

        assert!(
            matches!(
                error,
                DbError::ExchangeChainMismatch { exchange_id, chain: 8453, exchange_chain: 1, .. }
                    if exchange_id == elsewhere.id
            ),
            "expected ExchangeChainMismatch, got {error:?}",
        );
        assert_eq!(manager_rows(&db), 0, "a refused manager writes nothing");
    }

    #[test]
    fn a_pool_manager_requires_an_existing_exchange() {
        let db = write_db();
        let error = db
            .upsert_pool_manager(MANAGER, 8453, "uniswap_v4", Some(STATE_VIEW), 9999)
            .unwrap_err();
        assert!(
            matches!(error, DbError::MissingRow(ref message) if message.contains("9999")),
            "expected MissingRow, got {error:?}",
        );
        assert_eq!(manager_rows(&db), 0, "a refused manager writes nothing");
    }

    #[test]
    fn a_pool_manager_upsert_stays_idempotent_and_updates_in_place() {
        let db = write_db();
        let exchange = db
            .upsert_exchange(8453, "uniswap_v4", FACTORY, None)
            .unwrap();
        let other_state_view = address!("0x0000000000000000000000000000000000000002");

        let first = db
            .upsert_pool_manager(MANAGER, 8453, "uniswap_v4", Some(STATE_VIEW), exchange.id)
            .unwrap();
        let second = db
            .upsert_pool_manager(
                MANAGER,
                8453,
                "uniswap_v4",
                Some(other_state_view),
                exchange.id,
            )
            .unwrap();
        let third = db
            .upsert_pool_manager(
                MANAGER,
                8453,
                "uniswap_v4",
                Some(other_state_view),
                exchange.id,
            )
            .unwrap();

        assert_eq!(second.id, first.id, "the upsert keeps one row per identity");
        assert_eq!(second.state_view, Some(other_state_view));
        assert_eq!(first.address.to_checksum(None), MANAGER.to_checksum(None));
        assert_eq!(first.kind, "uniswap_v4");
        assert_eq!(third, second, "identical recall is a no-op");
        assert_eq!(manager_rows(&db), 1);
    }

    /// Exclusive maintenance and the configuration capability exclude each
    /// other in both acquisition orders: a maintenance reshaping a file never
    /// has a configuration writer inside it, and a live writer refuses it.
    #[test]
    fn the_capability_and_exclusive_maintenance_exclude_each_other() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("config.db");
        crate::ops::create_new_database(&database).unwrap();

        let maintenance = crate::maintenance::MaintenanceGuard::acquire(&database).unwrap();
        assert!(
            matches!(
                ExchangeConfigWriter::open(&database),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "a configuration writer is refused while maintenance is exclusive",
        );
        drop(maintenance);

        let writer = ExchangeConfigWriter::open(&database).unwrap();
        assert!(
            matches!(
                crate::maintenance::MaintenanceGuard::acquire(&database),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "maintenance is refused while a configuration writer holds",
        );
        let row = writer
            .upsert_exchange(1, "uniswap_v3", FACTORY, None)
            .unwrap();
        assert_eq!(row.chain_id, 1);
        drop(writer);
        drop(crate::maintenance::MaintenanceGuard::acquire(&database).unwrap());
    }

    #[test]
    fn an_in_memory_target_is_refused_at_the_boundary() {
        let error = ExchangeConfigWriter::open(Path::new(":memory:"))
            .err()
            .unwrap();
        assert!(
            matches!(
                error,
                DbError::Io(ref io) if io.kind() == std::io::ErrorKind::InvalidInput
            ),
            "expected the :memory: refusal, got {error:?}",
        );
        assert!(
            !std::env::current_dir()
                .unwrap()
                .join(":memory:.maintenance.lock")
                .exists(),
            "a refused target leaves no fence artifact behind",
        );
    }

    /// Every configuration operation reaches the file the capability names, and
    /// a separate read handle observes the rows it committed.
    #[test]
    fn the_capability_writes_a_file_a_reader_observes() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("config.db");
        crate::ops::create_new_database(&database).unwrap();
        let writer = ExchangeConfigWriter::open(&database).unwrap();
        assert_eq!(writer.database(), database.canonicalize().unwrap());

        let exchange = writer
            .upsert_exchange(8453, "uniswap_v4", FACTORY, Some(DEPLOYER))
            .unwrap();
        let activation = writer
            .activate(&ExchangeActivationSeed {
                chain_id: 8453,
                name: "uniswap_v4",
                factory: FACTORY,
                deployer: Some(DEPLOYER),
                pool_manager: None,
            })
            .unwrap();
        assert_eq!(activation.exchange_id, exchange.id);
        assert!(!activation.already_active);
        let manager = writer
            .upsert_pool_manager(MANAGER, 8453, "uniswap_v4", Some(STATE_VIEW), exchange.id)
            .unwrap();
        drop(writer);

        let (reader, _state) = DegenbotDb::open(&database).unwrap();
        let fetched = reader.fetch_exchange(exchange.id).unwrap().unwrap();
        assert!(fetched.active, "activation reached the file");
        assert_eq!(
            stored_cursor(&reader, exchange.id),
            (None, Some("cold_boot".to_string())),
        );
        assert_eq!(
            reader
                .fetch_pool_manager_id_by_address(8453, &MANAGER.to_checksum(None))
                .unwrap(),
            Some(manager.id),
        );
    }

    fn open_writer() -> (tempfile::TempDir, ExchangeConfigWriter) {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("config.db");
        crate::ops::create_new_database(&database).unwrap();
        let writer = ExchangeConfigWriter::open(&database).unwrap();
        (directory, writer)
    }

    fn v4_seed(name: &str) -> ExchangeActivationSeed<'_> {
        ExchangeActivationSeed {
            chain_id: 8453,
            name,
            factory: FACTORY,
            deployer: Some(DEPLOYER),
            pool_manager: Some(PoolManagerRegistration {
                address: MANAGER,
                state_view: STATE_VIEW,
            }),
        }
    }

    /// A legacy Alembic file whose `exchanges` table predates the head's resume
    /// claim: the capability heals it before it participates, so its own
    /// head-shaped activation SQL never meets a pre-head table.
    #[test]
    fn a_legacy_alembic_file_is_healed_before_the_capability_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        crate::ops::create_new_database(&path).unwrap();
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "DROP TABLE exchanges;\n\
                 CREATE TABLE exchanges (\n\
                     id INTEGER NOT NULL PRIMARY KEY,\n\
                     chain_id INTEGER NOT NULL,\n\
                     name TEXT NOT NULL,\n\
                     active BOOLEAN NOT NULL,\n\
                     last_update_block INTEGER,\n\
                     factory VARCHAR(42) NOT NULL,\n\
                     deployer VARCHAR(42)\n\
                 );\n\
                 DROP TABLE _degenbot_db_schema_version;\n\
                 CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL);\n\
                 INSERT INTO alembic_version (version_num) VALUES ('e0aaad8ad486');",
            )
            .unwrap();
        }

        let writer = ExchangeConfigWriter::open(&path).unwrap();
        let activation = writer
            .activate(&ExchangeActivationSeed {
                chain_id: 8453,
                name: "uniswap_v4",
                factory: FACTORY,
                deployer: Some(DEPLOYER),
                pool_manager: None,
            })
            .unwrap();

        assert!(!activation.already_active);
        assert_eq!(
            manager_rows_of(&writer),
            0,
            "the inactive activation registers no pool manager"
        );
    }

    fn manager_rows_of(writer: &ExchangeConfigWriter) -> i64 {
        writer
            .handle
            .lock()
            .query_row("SELECT COUNT(*) FROM pool_managers", [], |row| row.get(0))
            .unwrap()
    }

    /// The singleton row's stored `state_view`, as checksummed.
    fn manager_state_view(writer: &ExchangeConfigWriter) -> String {
        writer
            .handle
            .lock()
            .query_row("SELECT state_view FROM pool_managers", [], |row| row.get(0))
            .unwrap()
    }

    /// Activation is one action: the get-or-create, the cursor-state-machine
    /// flag, and the V4 manager row are one transaction's effects.
    #[test]
    fn an_activation_registers_the_row_and_its_manager_together() {
        let (_directory, writer) = open_writer();

        let first = writer.activate(&v4_seed("uniswap_v4")).unwrap();

        assert_eq!(
            first,
            ExchangeActivation {
                exchange_id: first.exchange_id,
                already_active: false,
            }
        );
        assert!(active(&writer.handle, first.exchange_id));
        assert_eq!(
            stored_cursor(&writer.handle, first.exchange_id),
            (None, Some("cold_boot".to_string())),
        );
        assert_eq!(
            manager_rows_of(&writer),
            1,
            "the singleton row came with it"
        );

        let second = writer.activate(&v4_seed("uniswap_v4")).unwrap();
        assert_eq!(
            second.exchange_id, first.exchange_id,
            "one row per identity"
        );
        assert!(second.already_active, "a re-stated activation is not one");
        assert_eq!(manager_rows_of(&writer), 1);
    }

    /// A refused activation writes none of the action's effects, the manager row
    /// included: nothing may leave an active exchange behind.
    #[test]
    fn a_refused_activation_writes_no_manager_row() {
        let (_directory, writer) = open_writer();
        let row = writer
            .upsert_exchange(8453, "uniswap_v4", FACTORY, Some(DEPLOYER))
            .unwrap();
        store_cursor(&writer.handle, row.id, Some(100), None);

        let error = writer.activate(&v4_seed("uniswap_v4")).unwrap_err();

        assert!(
            matches!(
                error,
                DbError::CursorResetRequired { exchange_id, .. } if exchange_id == row.id
            ),
            "expected CursorResetRequired, got {error:?}",
        );
        assert!(
            !active(&writer.handle, row.id),
            "a refused activation writes nothing"
        );
        assert_eq!(manager_rows_of(&writer), 0);
    }

    /// A re-stated activation is not a manager repair: it writes nothing at all,
    /// and the explicit upsert is what registers or repairs the singleton row.
    #[test]
    fn an_already_active_activation_repairs_no_manager() {
        let (_directory, writer) = open_writer();
        let first = writer.activate(&v4_seed("uniswap_v4")).unwrap();
        let other_state_view = address!("0x0000000000000000000000000000000000000003");

        let second = writer
            .activate(&ExchangeActivationSeed {
                chain_id: 8453,
                name: "uniswap_v4",
                factory: FACTORY,
                deployer: Some(DEPLOYER),
                pool_manager: Some(PoolManagerRegistration {
                    address: MANAGER,
                    state_view: other_state_view,
                }),
            })
            .unwrap();

        assert!(second.already_active, "a re-stated activation is not one");
        assert_eq!(second.exchange_id, first.exchange_id);
        assert_eq!(
            manager_state_view(&writer),
            STATE_VIEW.to_checksum(None),
            "the re-stated activation left the manager row exactly as it was"
        );

        writer
            .upsert_pool_manager(
                MANAGER,
                8453,
                "uniswap_v4",
                Some(other_state_view),
                first.exchange_id,
            )
            .unwrap();
        assert_eq!(
            manager_state_view(&writer),
            other_state_view.to_checksum(None),
            "the explicit upsert is the repair path"
        );
    }

    /// Deactivation names what it found — an absent pair and an already-dormant
    /// row are distinct answers — and moves the flag alone.
    #[test]
    fn a_named_deactivation_reports_what_it_found() {
        let (_directory, writer) = open_writer();

        assert_eq!(
            writer.deactivate_named(8453, "uniswap_v4").unwrap(),
            ExchangeDeactivation::NoEntry,
        );

        let row = writer.activate(&v4_seed("uniswap_v4")).unwrap();
        store_cursor(
            &writer.handle,
            row.exchange_id,
            Some(19_000_000),
            Some("forward"),
        );

        assert_eq!(
            writer.deactivate_named(8453, "uniswap_v4").unwrap(),
            ExchangeDeactivation::Deactivated {
                exchange_id: row.exchange_id,
            },
        );
        assert!(!active(&writer.handle, row.exchange_id));
        assert_eq!(
            stored_cursor(&writer.handle, row.exchange_id),
            (Some(19_000_000), Some("forward".to_string())),
            "deactivation preserves exact forward progress",
        );
        assert_eq!(
            writer.deactivate_named(8453, "uniswap_v4").unwrap(),
            ExchangeDeactivation::AlreadyInactive {
                exchange_id: row.exchange_id,
            },
        );
    }

    /// A name is a chain's own: another chain's row under the same slug is not
    /// this chain's exchange.
    #[test]
    fn a_named_deactivation_reads_its_own_chain() {
        let (_directory, writer) = open_writer();
        writer
            .upsert_exchange(1, "uniswap_v4", FACTORY, None)
            .unwrap();
        writer
            .activate(&ExchangeActivationSeed {
                chain_id: 1,
                name: "uniswap_v4",
                factory: FACTORY,
                deployer: None,
                pool_manager: None,
            })
            .unwrap();

        assert_eq!(
            writer.deactivate_named(8453, "uniswap_v4").unwrap(),
            ExchangeDeactivation::NoEntry,
        );
    }
}

/// The fixture-only Forward seed: the pool capture's exact resume claim, stated
/// and proved against the row it wrote.
#[cfg(all(test, feature = "sql-ledger"))]
#[expect(clippy::unwrap_used)]
mod forward_seed_tests {
    use super::*;
    use alloy::primitives::address;

    const FIXTURE_CHAIN: i64 = 1;
    const FACTORY_V3: Address = address!("0x1F98431c8aD98523631AE4a59f267346ea31F984");
    const HEIGHT: u64 = 26_102_621;

    fn open_writer() -> (tempfile::TempDir, ExchangeConfigWriter) {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("fixture.db");
        crate::ops::create_new_database(&database).unwrap();
        let writer = ExchangeConfigWriter::open(&database).unwrap();
        (directory, writer)
    }

    fn fixture(cursor_height: u64) -> PoolForwardFixture<'static> {
        PoolForwardFixture {
            chain_id: FIXTURE_CHAIN,
            name: "uniswap_v3",
            factory: FACTORY_V3,
            deployer: None,
            cursor_height,
        }
    }

    /// The stored claim, read through the capability's own handle so an assertion
    /// states what the database holds.
    fn stored_claim(
        writer: &ExchangeConfigWriter,
        exchange_id: i64,
    ) -> (bool, Option<i64>, String) {
        let connection = writer.handle.lock();
        connection
            .query_row(EXCHANGE_STORED_CLAIM, params![exchange_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap()
    }

    /// A recorded pool run resumes one block past the span's parent, so the seed
    /// states that height as its claim.
    #[test]
    fn a_fixture_pool_seed_states_the_exact_forward_claim() {
        let (_directory, writer) = open_writer();
        let exchange_id = writer.seed_forward_pool(&fixture(HEIGHT)).unwrap();

        assert_eq!(
            stored_claim(&writer, exchange_id),
            (
                true,
                Some(i64::try_from(HEIGHT).unwrap()),
                "forward".to_string()
            ),
            "the claim's stored triple IS the height the fixture stated"
        );
        let row = writer
            .handle
            .lock()
            .query_row(
                "SELECT chain_id, factory, deployer FROM exchanges WHERE id = ?1",
                params![exchange_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(row, (FIXTURE_CHAIN, FACTORY_V3.to_checksum(None), None));
    }

    #[test]
    fn a_repeated_fixture_seed_reuses_the_exchange_row() {
        let (_directory, writer) = open_writer();
        let first = writer.seed_forward_pool(&fixture(HEIGHT)).unwrap();
        let second = writer.seed_forward_pool(&fixture(HEIGHT + 1)).unwrap();

        assert_eq!(second, first, "one exchange row per (chain, name)");
        assert_eq!(
            stored_claim(&writer, first),
            (
                true,
                Some(i64::try_from(HEIGHT + 1).unwrap()),
                "forward".to_string()
            ),
            "a re-seed states the later claim instead of stacking rows"
        );
    }

    #[test]
    fn an_unstorable_fixture_height_is_refused_without_writing() {
        let (_directory, writer) = open_writer();
        let error = writer.seed_forward_pool(&fixture(u64::MAX)).unwrap_err();

        assert!(
            matches!(error, DbError::Io(ref io) if io.kind() == std::io::ErrorKind::InvalidInput),
            "an unstorable height is an unstatable seed, got {error:?}"
        );
        let rows: i64 = writer
            .handle
            .lock()
            .query_row("SELECT COUNT(*) FROM exchanges", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0, "a refused claim writes no exchange row");
    }
}
