//! The supported-registration capability: the ONE composition that creates the
//! rows an operator never has to CREATE by hand.
//!
//! A console's write seams (a fresh `database reset`, a `pool update`, an `aave
//! update`) each need the supported exchanges and Aave markets to exist before
//! they can do their own work, so each of them registers whatever is missing
//! instead of refusing an unseeded database. The set of supported identities
//! belongs to the caller — a deployment registry, not this crate — so the plan
//! is stated as [`SupportedRegistrations`] and every identity in it arrives
//! resolved.
//!
//! [`SupportedRegistrationWriter::register`] is that whole composition in ONE
//! transaction: for each planned exchange, the `(chain_id, name)` existence read
//! that gates it, the get-or-create write, its V4 `pool_managers` row, and for
//! each planned market the market-existence read and the bare market row. A
//! registration is idempotent because the gate is a read *inside* the same
//! transaction that would write: a second pass finds every row it would create
//! and writes nothing, and a refusal anywhere rolls the entire set back rather
//! than leaving a database that is half registered.
//!
//! # What the capability does not decide
//!
//! It reads no registry, resolves no deployment, and knows no chain: `factory`,
//! `deployer`, and the V4 singleton addresses are the caller's facts. It also
//! does not activate anything. An auto-registered exchange row is inactive and
//! complete by construction, and an auto-registered market row is BARE — no
//! `POOL_ADDRESS_PROVIDER` / GHO substrate and no bootstrap stamp — because
//! activation is the operator's explicit step
//! ([`crate::exchange_config::ExchangeConfigWriter::activate`],
//! [`crate::aave_lifecycle::AaveLifecycleWriter::activate`]).
//!
//! # The capability
//!
//! [`SupportedRegistrationWriter`] holds one write-capable [`DegenbotDb`] and one
//! [`ParticipantGuard`] for its lifetime: exclusive maintenance is refused while
//! it lives, it is refused while maintenance is exclusive, and readers and other
//! shared participants coexist with it. It owns both and hands out neither.

use std::path::{Path, PathBuf};

use alloy::primitives::Address;

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::exchange_config::PoolManagerRegistration;
use crate::maintenance::{MaintenanceGuard, ParticipantGuard};
use crate::ops::canonical_database_path;

/// One supported `(chain, DEX)` pair to register inactive.
#[derive(Clone, Copy, Debug)]
pub struct ExchangeRegistration<'a> {
    /// The chain the exchange belongs to.
    pub chain_id: i64,
    /// The DEX name slug stored in `exchanges.name`.
    pub name: &'a str,
    /// The DB `exchanges.factory` value.
    pub factory: Address,
    /// The DB `exchanges.deployer` value (`None` = factory).
    pub deployer: Option<Address>,
    /// The V4 `pool_managers` row the pair carries, when it is the singleton.
    pub pool_manager: Option<PoolManagerRegistration>,
}

/// One supported Aave V3 market to register inactive and bare.
#[derive(Clone, Copy, Debug)]
pub struct AaveMarketRegistration<'a> {
    /// The chain the market belongs to.
    pub chain_id: i64,
    /// The market name stored in `aave_v3_markets.name`.
    pub name: &'a str,
}

/// The supported set one registration states.
#[derive(Clone, Copy, Debug)]
pub struct SupportedRegistrations<'a> {
    /// Every supported exchange pair, in the caller's order.
    pub exchanges: &'a [ExchangeRegistration<'a>],
    /// Every supported Aave market, in the caller's order.
    pub aave_markets: &'a [AaveMarketRegistration<'a>],
}

/// One row a registration created: the identity it registered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisteredSupported {
    /// The chain the row belongs to.
    pub chain_id: i64,
    /// The name the row was stored under.
    pub name: String,
}

/// What one registration created, family by family.
///
/// A registration reports the rows it created, not the rows it found: an empty
/// report is the idempotent second pass, and the identities let the caller state
/// one success line per row it actually registered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SupportedRegistrationReport {
    exchanges: Vec<RegisteredSupported>,
    aave_markets: Vec<RegisteredSupported>,
}

impl SupportedRegistrationReport {
    /// The exchange pairs this registration created, in plan order.
    #[must_use]
    pub fn exchanges(&self) -> &[RegisteredSupported] {
        &self.exchanges
    }

    /// The Aave markets this registration created, in plan order.
    #[must_use]
    pub fn aave_markets(&self) -> &[RegisteredSupported] {
        &self.aave_markets
    }
}

/// The registration capability: one write-capable handle plus the database's
/// shared maintenance participation for its whole lifetime.
///
/// See this module's documentation for the one-transaction composition and for
/// what the capability deliberately leaves to its caller.
pub struct SupportedRegistrationWriter {
    handle: DegenbotDb,
    database: PathBuf,
    _participation: ParticipantGuard,
}

impl SupportedRegistrationWriter {
    /// Open the registration capability over `path`.
    ///
    /// The shared participation hold is taken BEFORE the connection is opened,
    /// so a database maintenance is reshaping is never opened for a write, and
    /// the hold lives exactly as long as the capability does.
    ///
    /// The capability is file-backed by definition: the rows it writes are read
    /// by the update a write seam runs next, so an in-memory target is refused
    /// rather than handed a private database no one else can observe.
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
        if path == Path::new(MaintenanceGuard::IN_MEMORY) {
            return Err(DbError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "a supported-registration writer needs a file-backed database: the rows it \
                 writes are read by the run that follows",
            )));
        }
        let participation = ParticipantGuard::acquire(path)?;
        let database = canonical_database_path(path)?;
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

    /// Register every planned identity that is missing, in ONE transaction.
    ///
    /// Each exchange is gated by its own `(chain_id, name)` existence read and
    /// each market by its own, so the composition is idempotent: the second pass
    /// over the same plan creates nothing. Every created row is inactive, and
    /// every created market is bare.
    ///
    /// # Errors
    ///
    /// [`DbError::ExchangeChainMismatch`] or [`DbError::MissingRow`] when a
    /// planned manager row cannot attach to its own exchange, [`DbError::Decode`]
    /// when a stored row does not decode, and [`DbError::Sqlite`] on a query
    /// failure. Nothing is written on any of them: the whole set commits or none
    /// of it does.
    pub fn register(
        &self,
        supported: &SupportedRegistrations<'_>,
    ) -> Result<SupportedRegistrationReport, DbError> {
        let mut connection = self.handle.lock();
        let transaction = connection.transaction()?;
        let mut report = SupportedRegistrationReport::default();
        for exchange in supported.exchanges {
            if DegenbotDb::fetch_exchange_by_name_on_conn(
                &transaction,
                exchange.chain_id,
                exchange.name,
            )?
            .is_some()
            {
                continue;
            }
            let row = DegenbotDb::upsert_exchange_on_conn(
                &transaction,
                exchange.chain_id,
                exchange.name,
                exchange.factory,
                exchange.deployer,
            )?;
            if let Some(manager) = exchange.pool_manager {
                DegenbotDb::upsert_pool_manager_on_conn(
                    &transaction,
                    manager.address,
                    exchange.chain_id,
                    exchange.name,
                    Some(manager.state_view),
                    row.id,
                )?;
            }
            report.exchanges.push(RegisteredSupported {
                chain_id: exchange.chain_id,
                name: exchange.name.to_owned(),
            });
        }
        for market in supported.aave_markets {
            if DegenbotDb::fetch_aave_market_by_name_on_conn(
                &transaction,
                market.chain_id,
                market.name,
            )?
            .is_some()
            {
                continue;
            }
            DegenbotDb::register_aave_market_on_conn(&transaction, market.chain_id, market.name)?;
            report.aave_markets.push(RegisteredSupported {
                chain_id: market.chain_id,
                name: market.name.to_owned(),
            });
        }
        transaction.commit()?;
        Ok(report)
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::exchange_config::{ExchangeActivationSeed, ExchangeConfigWriter};
    use alloy::primitives::address;
    use rusqlite::params;

    const FACTORY_V3: Address = address!("0x1F98431c8aD98523631AE4a59f267346ea31F984");
    const DEPLOYER_V3: Address = address!("0x02276A281287Fd86c88DD4a0B5F62Fde4Be243C6");
    const MANAGER: Address = address!("0x000000000004444c5dc75cB358380D2e3dE08A90");
    const STATE_VIEW: Address = address!("0x7fFE42C4a5DEeA5b0feC41C94C136Cf115597227");

    const MARKET: &str = "Aave Ethereum Market";

    fn open(dir: &tempfile::TempDir) -> (PathBuf, SupportedRegistrationWriter) {
        let path = dir.path().join("supported.db");
        crate::ops::create_new_database(&path).unwrap();
        let writer = SupportedRegistrationWriter::open(&path).unwrap();
        (path, writer)
    }

    fn plan<'a>(
        exchanges: &'a [ExchangeRegistration<'a>],
        markets: &'a [AaveMarketRegistration<'a>],
    ) -> SupportedRegistrations<'a> {
        SupportedRegistrations {
            exchanges,
            aave_markets: markets,
        }
    }

    fn v3(name: &str, chain_id: i64) -> ExchangeRegistration<'_> {
        ExchangeRegistration {
            chain_id,
            name,
            factory: FACTORY_V3,
            deployer: Some(DEPLOYER_V3),
            pool_manager: None,
        }
    }

    fn v4<'a>() -> ExchangeRegistration<'a> {
        ExchangeRegistration {
            chain_id: 1,
            name: "uniswap_v4",
            factory: MANAGER,
            deployer: None,
            pool_manager: Some(PoolManagerRegistration {
                address: MANAGER,
                state_view: STATE_VIEW,
            }),
        }
    }

    fn count(database: &Path, table: &str) -> i64 {
        let connection = rusqlite::Connection::open(database).unwrap();
        connection
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    fn active(database: &Path, table: &str, name: &str) -> Option<bool> {
        let connection = rusqlite::Connection::open(database).unwrap();
        connection
            .query_row(
                &format!("SELECT active FROM {table} WHERE chain_id = 1 AND name = ?1"),
                params![name],
                |row| row.get(0),
            )
            .ok()
    }

    #[test]
    fn a_registration_creates_every_missing_identity_inactive() {
        let dir = tempfile::tempdir().unwrap();
        let (database, writer) = open(&dir);
        let exchanges = [v3("uniswap_v3", 1), v4()];
        let markets = [AaveMarketRegistration {
            chain_id: 1,
            name: MARKET,
        }];

        let report = writer.register(&plan(&exchanges, &markets)).unwrap();

        assert_eq!(
            report.exchanges(),
            [
                RegisteredSupported {
                    chain_id: 1,
                    name: "uniswap_v3".to_string(),
                },
                RegisteredSupported {
                    chain_id: 1,
                    name: "uniswap_v4".to_string(),
                },
            ],
            "the report states the rows this pass created, in plan order",
        );
        assert_eq!(report.aave_markets().len(), 1);
        assert_eq!(count(&database, "exchanges"), 2);
        assert_eq!(count(&database, "pool_managers"), 1);
        assert_eq!(count(&database, "aave_v3_markets"), 1);
        for (table, name) in [
            ("exchanges", "uniswap_v3"),
            ("exchanges", "uniswap_v4"),
            ("aave_v3_markets", MARKET),
        ] {
            assert_eq!(
                active(&database, table, name),
                Some(false),
                "{name} registers inactive",
            );
        }
        assert_eq!(
            count(&database, "aave_v3_contracts"),
            0,
            "a registered market is bare: its substrate is activation's"
        );
    }

    #[test]
    fn a_second_registration_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (database, writer) = open(&dir);
        let exchanges = [v3("uniswap_v3", 1), v4()];
        let markets = [AaveMarketRegistration {
            chain_id: 1,
            name: MARKET,
        }];
        writer.register(&plan(&exchanges, &markets)).unwrap();

        let second = writer.register(&plan(&exchanges, &markets)).unwrap();

        assert!(second.exchanges().is_empty(), "idempotent: nothing new");
        assert!(second.aave_markets().is_empty(), "idempotent: nothing new");
        assert_eq!(count(&database, "exchanges"), 2);
        assert_eq!(count(&database, "pool_managers"), 1);
        assert_eq!(count(&database, "aave_v3_markets"), 1);
    }

    #[test]
    fn a_registration_never_rewrites_a_registered_rows_own_state() {
        let dir = tempfile::tempdir().unwrap();
        let (database, writer) = open(&dir);
        writer.register(&plan(&[v4()], &[])).unwrap();
        drop(writer);
        let config = ExchangeConfigWriter::open(&database).unwrap();
        config
            .activate(&ExchangeActivationSeed {
                chain_id: 1,
                name: "uniswap_v4",
                factory: MANAGER,
                deployer: None,
                pool_manager: Some(PoolManagerRegistration {
                    address: MANAGER,
                    state_view: STATE_VIEW,
                }),
            })
            .unwrap();
        drop(config);

        let writer = SupportedRegistrationWriter::open(&database).unwrap();
        let report = writer.register(&plan(&[v4()], &[])).unwrap();

        assert!(report.exchanges().is_empty());
        assert_eq!(
            active(&database, "exchanges", "uniswap_v4"),
            Some(true),
            "registration creates rows; activation stays the operator's step",
        );
    }

    /// The whole plan is ONE transaction: a refusal at the market half rolls the
    /// exchange half back instead of leaving a half-registered database.
    #[test]
    fn a_refused_registration_leaves_no_row_behind() {
        let dir = tempfile::tempdir().unwrap();
        let (database, writer) = open(&dir);
        {
            let connection = rusqlite::Connection::open(&database).unwrap();
            connection
                .execute_batch(
                    "CREATE TRIGGER refuse_market_insert BEFORE INSERT ON aave_v3_markets \
                     BEGIN SELECT RAISE(ABORT, 'refused'); END;",
                )
                .unwrap();
        }
        let exchanges = [v3("uniswap_v3", 1), v4()];
        let markets = [AaveMarketRegistration {
            chain_id: 1,
            name: MARKET,
        }];

        let error = writer.register(&plan(&exchanges, &markets)).unwrap_err();

        assert!(matches!(error, DbError::Sqlite(_)), "got {error:?}");
        assert_eq!(
            count(&database, "exchanges"),
            0,
            "the exchange half rolled back with the refused market"
        );
        assert_eq!(count(&database, "pool_managers"), 0);
        assert_eq!(count(&database, "aave_v3_markets"), 0);
    }

    #[test]
    fn an_in_memory_target_is_refused_at_the_boundary() {
        let error = SupportedRegistrationWriter::open(Path::new(MaintenanceGuard::IN_MEMORY))
            .err()
            .unwrap();
        assert!(
            matches!(
                error,
                DbError::Io(ref io) if io.kind() == std::io::ErrorKind::InvalidInput
            ),
            "expected the :memory: refusal, got {error:?}",
        );
    }

    #[test]
    fn the_capability_and_exclusive_maintenance_exclude_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let (database, writer) = open(&dir);
        assert!(
            matches!(
                MaintenanceGuard::acquire(&database),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "maintenance is refused while a registration writer holds",
        );
        drop(writer);
        let maintenance = MaintenanceGuard::acquire(&database).unwrap();
        assert!(
            matches!(
                SupportedRegistrationWriter::open(&database),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "a registration writer is refused while maintenance is exclusive",
        );
        drop(maintenance);
        assert_eq!(
            SupportedRegistrationWriter::open(&database)
                .unwrap()
                .database(),
            database.canonicalize().unwrap(),
        );
    }
}
