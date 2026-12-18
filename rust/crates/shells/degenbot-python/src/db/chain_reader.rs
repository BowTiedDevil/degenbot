//! `PyO3` seam for the chain-wide row reads — one owned, observation-backed
//! `DatabaseChainReader` (ADR-112 D3/D4; M1.7f).
//!
//! The reader holds one read handle over a degenbot `SQLite` file, the path it
//! was opened from, the chain it reads, and ONE chain observation acquired from
//! the shell's production adapter over `rpc_url` before the database is
//! opened. No RPC runs inside a `SQLite` transaction, every later lookup reuses
//! that one observation instead of minting one per read, and a build with no
//! observation adapter refuses loudly instead of fabricating a chain head.
//!
//! Each method opens ONE `observe_pool_chain` session over a chain-only
//! [`PoolChainScope`] and answers through that session's doors, so the rows it
//! returns are one cut and the session's shared maintenance participation
//! excludes maintenance for its lifetime. The scope names no pool family because
//! none of these lookups belongs to one: an exchange row, the token catalog, the
//! discovery rows, and the graph edition are chain facts.
//!
//! The row shapes are the ones the Python database mirror already reads
//! (`DiscoveryPoolRow`, `ExchangeRow`, `LiquidityPoolRow`), so a converting
//! consumer changes the call and nothing else. The token catalog projects to the
//! two facts a boundary resolver spends — the `{address: id}` index and the
//! chain's protocol-sentinel ids — because they are one snapshot: resolving them
//! apart could pair a token id from one cut with a sentinel row from another.
//!
//! No business logic (three-layer architecture, ADR-005).

use std::path::PathBuf;

use alloy::primitives::Address;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

use crate::bot::py_bot_io::parse_address_for_call;
use crate::chain_observation::acquire_observation;
use crate::db::db_open_err_to_py;
use crate::db::discovery_read::PyDiscoveryPoolRow;
use crate::db::pool_read::{PyExchangeRow, PyLiquidityPoolRow};
use crate::db::read_err_to_py;
use degenbot_db::read_session::{
    Observation, PoolChainReadSession, PoolChainScope, ReadError, TokenCatalog,
};
use degenbot_db::{DegenbotDb, DiscoveryPoolRow, GraphEdition};

/// Test-only handshake: a reader signals from inside its observation door
/// (the caller has already detached the GIL) so the GIL-release test waits for
/// that fact instead of sleeping a fixed interval.
#[cfg(test)]
static TEST_OBSERVE_ENTERED: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
fn notify_test_observe_entered() {
    let sender = TEST_OBSERVE_ENTERED
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().cloned());
    if let Some(sender) = sender {
        let _ = sender.send(());
    }
}

/// A read-only chain-wide row reader over a degenbot `SQLite` DB file.
///
/// Opens its own connection (WAL, `query_only=on`) from `database_path` and
/// holds the one observation every lookup is read against; the Python
/// `DatabaseChainReader` callers construct one per chain and delegate every read
/// to it.
#[pyclass(name = "DatabaseChainReader", frozen, module = "degenbot._ffi.db")]
pub struct PyDatabaseChainReader {
    db: DegenbotDb,
    database: PathBuf,
    chain_id: i64,
    observation: Observation,
}

#[pymethods]
impl PyDatabaseChainReader {
    /// `DatabaseChainReader(database_path, chain_id, rpc_url)`.
    ///
    /// The chain observation is acquired over `rpc_url` before the database is
    /// opened, so no `SQLite` connection exists while the endpoint is read.
    ///
    /// Raises `ValueError` if the observation cannot be acquired, or if the
    /// database cannot be opened at `database_path` (the refusal names the
    /// path) or has an unrecognized schema.
    #[new]
    #[pyo3(signature = (database_path, chain_id, rpc_url))]
    fn new(py: Python<'_>, database_path: &str, chain_id: i64, rpc_url: &str) -> PyResult<Self> {
        let observation = acquire_observation(py, rpc_url)?;
        Self::open(database_path, chain_id, observation)
    }

    /// `get_discovery_rows() -> list[DiscoveryPoolRow]`
    ///
    /// Every candidate pool on this reader's chain, in the raw discovery order
    /// (V2/V3 rows ascending by `pools.id`, then V4 rows ascending by
    /// `managed_pools.id`), from one read session.
    fn get_discovery_rows(&self, py: Python<'_>) -> PyResult<Vec<Py<PyDiscoveryPoolRow>>> {
        let rows = py
            .detach(|| self.discovery_rows())
            .map_err(|error| read_err_to_py(&error))?;
        rows.iter()
            .map(|row| Py::new(py, PyDiscoveryPoolRow::from_row(row)))
            .collect()
    }

    /// `get_token_catalog() -> dict`
    ///
    /// Keys: `token_ids` (`{checksummed_address: id}` over this chain's token
    /// rows) and `native_sentinel_ids` (`list[int]`, the chain's
    /// protocol-sentinel rows in protocol order, one id per row that exists).
    /// Both come from the ONE token catalog, so no caller can pair a token id
    /// with a sentinel row from another cut.
    fn get_token_catalog<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let catalog = py
            .detach(|| self.token_catalog())
            .map_err(|error| read_err_to_py(&error))?;
        let out = PyDict::new(py);
        let ids = PyDict::new(py);
        for (token, id) in catalog.tokens_with_ids() {
            ids.set_item(token.address.to_checksum(None), id)?;
        }
        out.set_item("token_ids", ids)?;
        out.set_item(
            "native_sentinel_ids",
            PyList::new(py, catalog.native_sentinel_ids())?,
        )?;
        Ok(out)
    }

    /// `get_graph_edition() -> tuple[int, int, int, int]`
    ///
    /// `(v2v3_count, v2v3_max_id, v4_count, v4_max_id)` for this chain, from
    /// one read session. The managed-pool half is scoped through its pool
    /// manager's chain.
    fn get_graph_edition(&self, py: Python<'_>) -> PyResult<(i64, i64, i64, i64)> {
        let edition = py
            .detach(|| self.graph_edition())
            .map_err(|error| read_err_to_py(&error))?;
        Ok((
            edition.v2v3_count,
            edition.v2v3_max_id,
            edition.v4_count,
            edition.v4_max_id,
        ))
    }

    /// `get_exchange(exchange_id) -> ExchangeRow | None`
    ///
    /// The `exchanges` row the id names when it belongs to this reader's chain,
    /// else `None`: an id that resolves a row on another chain never answers
    /// here.
    fn get_exchange(
        &self,
        py: Python<'_>,
        exchange_id: i64,
    ) -> PyResult<Option<Py<PyExchangeRow>>> {
        let row = py
            .detach(|| self.observe(|session| session.exchange(exchange_id)))
            .map_err(|error| read_err_to_py(&error))?;
        row.map(|row| Py::new(py, PyExchangeRow::from(row)))
            .transpose()
    }

    /// `get_exchange_by_name(name) -> ExchangeRow | None`
    ///
    /// The `exchanges` row this reader's chain stores under `name`, else
    /// `None`.
    fn get_exchange_by_name(
        &self,
        py: Python<'_>,
        name: &str,
    ) -> PyResult<Option<Py<PyExchangeRow>>> {
        let row = py
            .detach(|| self.observe(|session| session.exchange_by_name(name)))
            .map_err(|error| read_err_to_py(&error))?;
        row.map(|row| Py::new(py, PyExchangeRow::from(row)))
            .transpose()
    }

    /// `get_pool_row(address) -> LiquidityPoolRow | None`
    ///
    /// The `pools` row stored at `address` on this reader's chain, else
    /// `None`. The address is normalized at the boundary, and the lookup is
    /// chain-filtered, so the same address stored on another chain never answers.
    fn get_pool_row(
        &self,
        py: Python<'_>,
        address: &str,
    ) -> PyResult<Option<Py<PyLiquidityPoolRow>>> {
        let address = Address::from(parse_address_for_call(address)?);
        let row = py
            .detach(|| self.observe(|session| session.pool_row(address)))
            .map_err(|error| read_err_to_py(&error))?;
        row.map(|row| Py::new(py, PyLiquidityPoolRow::from(row)))
            .transpose()
    }
}

impl PyDatabaseChainReader {
    /// Open the read handle once the caller already holds the observation, so
    /// the Python constructor and the module's tests share one open path.
    fn open(
        database_path: &str,
        chain_id: i64,
        observation: crate::chain_observation::AcquiredObservation,
    ) -> PyResult<Self> {
        let observation = observation.into_inner();
        let database = PathBuf::from(database_path);
        let (db, _state) =
            DegenbotDb::open(&database).map_err(|error| db_open_err_to_py(&database, &error))?;
        Ok(Self {
            db,
            database,
            chain_id,
            observation,
        })
    }

    /// One chain-wide read session over this reader's database, read against the
    /// observation acquired at construction.
    fn observe<R>(
        &self,
        read: impl FnOnce(&PoolChainReadSession<'_>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError> {
        let scope = PoolChainScope::chain(&self.database, self.chain_id)?;
        #[cfg(test)]
        notify_test_observe_entered();
        self.db.observe_pool_chain(&scope, self.observation, read)
    }

    /// The chain's candidate-pool rows, through one session.
    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path cannot satisfy the door's late-bound session lifetime, so the \
                  closure states the call instead"
    )]
    fn discovery_rows(&self) -> Result<Vec<DiscoveryPoolRow>, ReadError> {
        self.observe(|session| session.discovery_rows())
    }

    /// The chain's token catalog, through one session.
    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path cannot satisfy the door's late-bound session lifetime, so the \
                  closure states the call instead"
    )]
    fn token_catalog(&self) -> Result<TokenCatalog, ReadError> {
        self.observe(|session| session.token_catalog())
    }

    /// The chain's graph-edition fingerprint, through one session.
    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path cannot satisfy the door's late-bound session lifetime, so the \
                  closure states the call instead"
    )]
    fn graph_edition(&self) -> Result<GraphEdition, ReadError> {
        self.observe(|session| session.graph_edition())
    }
}

#[cfg(test)]
#[expect(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
// reason: a seam test refuses by panicking — a fixture or a binding that answered
// the wrong shape must stop the test.
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use degenbot_db::fixture::FixtureDb;
    use degenbot_db::read_session::{
        CursorPeek, FinalityFacts, ObservationError, ObservationFacts, ObservationProvider,
    };

    use super::*;

    /// One injected provider: the endpoint is not what a reader's own lookups are
    /// under test for, so the tests mint the evidence through the crate's public
    /// validation instead of dialing a node.
    struct FakeHead;

    impl ObservationProvider for FakeHead {
        type Observe<'a> = std::future::Ready<Result<ObservationFacts, ObservationError>>;
        type Finalize<'a> = std::future::Ready<Result<FinalityFacts, ObservationError>>;

        fn observe(&self) -> Self::Observe<'_> {
            std::future::ready(Ok(ObservationFacts {
                observed_at_ms: 1_000,
                chain_head: 21_000_000,
                finalized: None,
            }))
        }

        fn finalize(&self, _peek: CursorPeek) -> Self::Finalize<'_> {
            std::future::ready(Err(ObservationError::Provider {
                fault: "this test reader never proves finality".to_string(),
            }))
        }
    }

    fn observation() -> Observation {
        crate::provider_seam::drive(Observation::acquire(&FakeHead))
            .expect("the fake facts are chain facts")
    }

    static NEXT_TEMP_DB: AtomicU64 = AtomicU64::new(0);

    /// One test-owned temp DB: unique path, seeded on demand, and removed on
    /// drop (a failed removal fails the test loudly).
    struct TempDb {
        path: PathBuf,
    }

    impl TempDb {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "degenbot_chain_reader_{label}_{}_{}.db",
                std::process::id(),
                NEXT_TEMP_DB.fetch_add(1, Ordering::Relaxed)
            ));
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn path_string(&self) -> String {
            self.path.to_string_lossy().into_owned()
        }

        fn seed(&self) {
            let (db, _state) = FixtureDb::open_for_writes(&self.path).unwrap();
            let conn = db.lock();
            conn.execute_batch(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES
               (1, 1, '0x1111111111111111111111111111111111111111'),
               (2, 1, '0x2222222222222222222222222222222222222222'),
               (3, 10, '0x1111111111111111111111111111111111111111');
             INSERT INTO exchanges (id, chain_id, name, active, factory) VALUES
               (1, 1, 'chain-one', 1, '0x1111111111111111111111111111111111111111'),
               (2, 10, 'chain-ten', 1, '0x1111111111111111111111111111111111111111');
             INSERT INTO pools
               (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES
               (2, '0x1111111111111111111111111111111111111111', 1, 'uniswap_v2', 1, 2, 1),
               (7, '0x2222222222222222222222222222222222222222', 1, 'uniswap_v3', 1, 2, 1),
               (100, '0x3333333333333333333333333333333333333333', 10, 'uniswap_v2', 3, 3, 2);
             INSERT INTO pool_managers (id, address, chain, kind, exchange_id) VALUES
               (20, '0x1111111111111111111111111111111111111111', 1, 'uniswap_v4', 1),
               (21, '0x1111111111111111111111111111111111111111', 10, 'uniswap_v4', 2);
             INSERT INTO managed_pools (id, kind, manager_id) VALUES
               (4, 'uniswap_v4', 20), (9, 'uniswap_v4', 20), (100, 'uniswap_v4', 21);
             INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator)
               VALUES (2, 3, 3, 1000);
             INSERT INTO uniswap_v3_pools
               (pool_id, tick_spacing, liquidity_update_block, liquidity_update_log_index,
                fee_token0, fee_token1, fee_denominator) VALUES
               (7, 60, 100, 0, 500, 500, 1000000);
             INSERT INTO uniswap_v4_pools
               (managed_pool_id, pool_hash, hooks, currency0_id, currency1_id,
                fee_currency0, fee_currency1, fee_denominator, tick_spacing,
                liquidity_update_block) VALUES
               (4, '0x0000000000000000000000000000000000000000000000000000000000000001',
                '0x0000000000000000000000000000000000000000', 1, 2, 500, 500, 1000000, 10, 100),
               (9, '0x0000000000000000000000000000000000000000000000000000000000000002',
                '0x0000000000000000000000000000000000000000', 1, 2, 500, 500, 1000000, 10, 100);",
            )
            .unwrap();
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            match std::fs::remove_file(&self.path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    panic!("failed to remove temp DB {}: {error}", self.path.display())
                }
            }
        }
    }

    impl PyDatabaseChainReader {
        fn with_test_observation(database_path: &str, chain_id: i64) -> PyResult<Self> {
            Self::open(
                database_path,
                chain_id,
                crate::chain_observation::AcquiredObservation::for_test(observation()),
            )
        }
    }

    #[test]
    fn the_reader_answers_every_lookup_from_its_chain() {
        let path = TempDb::new("lookups");
        path.seed();
        let path_string = path.path_string();

        Python::attach(|py| {
            let reader = PyDatabaseChainReader::with_test_observation(&path_string, 1).unwrap();

            let rows = reader.get_discovery_rows(py).unwrap();
            assert_eq!(rows.len(), 4, "two V2/V3 rows and two managed pools");

            let catalog = reader.get_token_catalog(py).unwrap();
            let ids = catalog.get_item("token_ids").unwrap().unwrap();
            let ids = ids.cast::<PyDict>().unwrap();
            assert_eq!(ids.len(), 2);
            assert_eq!(
                ids.get_item("0x1111111111111111111111111111111111111111")
                    .unwrap()
                    .unwrap()
                    .extract::<u64>()
                    .unwrap(),
                1
            );
            assert!(catalog
                .get_item("native_sentinel_ids")
                .unwrap()
                .unwrap()
                .cast::<PyList>()
                .unwrap()
                .is_empty());

            assert_eq!(reader.get_graph_edition(py).unwrap(), (2, 7, 2, 9));

            let exchange = reader.get_exchange(py, 1).unwrap().unwrap();
            assert_eq!(
                exchange
                    .bind(py)
                    .getattr("name")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "chain-one"
            );
            assert!(
                reader.get_exchange(py, 2).unwrap().is_none(),
                "exchange 2 is chain 10's row"
            );

            let named = reader
                .get_exchange_by_name(py, "chain-one")
                .unwrap()
                .unwrap();
            assert_eq!(
                named
                    .bind(py)
                    .getattr("id")
                    .unwrap()
                    .extract::<i64>()
                    .unwrap(),
                1
            );
            assert!(reader
                .get_exchange_by_name(py, "chain-ten")
                .unwrap()
                .is_none());

            let pool = reader
                .get_pool_row(py, "0x1111111111111111111111111111111111111111")
                .unwrap()
                .unwrap();
            assert_eq!(
                pool.bind(py)
                    .getattr("id")
                    .unwrap()
                    .extract::<i64>()
                    .unwrap(),
                2
            );
            assert!(reader
                .get_pool_row(py, "0x3333333333333333333333333333333333333333")
                .unwrap()
                .is_none());
        });
    }

    #[test]
    fn the_reader_is_registered_on_the_db_submodule() {
        Python::attach(|py| {
            let db = crate::db::db::_PYO3_DEF.make_module(py).unwrap();
            let db = db.bind(py);
            assert!(db.hasattr("DatabaseChainReader").unwrap());
        });
    }

    #[test]
    fn an_unreadable_database_names_its_path() {
        let path = TempDb::new("not_a_database");
        std::fs::write(path.path(), b"not a sqlite database").unwrap();
        let path_string = path.path_string();

        Python::attach(|_py| {
            let error = PyDatabaseChainReader::open(
                &path_string,
                1,
                crate::chain_observation::AcquiredObservation::for_test(observation()),
            )
            .err()
            .expect("a text file is not a database");
            let message = error.to_string();
            assert!(
                message.contains("cannot open database at"),
                "the refusal names the open: {message}"
            );
            assert!(
                message.contains(&path_string),
                "the refusal names the path: {message}"
            );
        });
    }

    #[test]
    fn sqlite_wait_releases_gil() {
        let path = TempDb::new("gil_release");
        path.seed();
        let path_string = path.path_string();
        let (locking_db, _state) = FixtureDb::open_for_writes(path.path()).unwrap();
        let lock_connection = locking_db.lock();
        lock_connection.execute_batch("BEGIN EXCLUSIVE").unwrap();

        let (entered_tx, entered_rx) = mpsc::channel();
        *super::TEST_OBSERVE_ENTERED.lock().unwrap() = Some(entered_tx);
        let caller_path = path_string.clone();
        let caller = thread::spawn(move || {
            Python::attach(|py| {
                let reader = PyDatabaseChainReader::with_test_observation(&caller_path, 1).unwrap();
                reader.get_graph_edition(py).unwrap();
            });
        });

        // The reader signals from inside the observation door, after the GIL
        // is released and before SQLite's blocked read runs; only then does
        // the probe try to attach. A reader that held the GIL across the wait
        // would keep the probe parked.
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the reader never entered its detached observation door");
        *super::TEST_OBSERVE_ENTERED.lock().unwrap() = None;

        let (probe_tx, probe_rx) = mpsc::channel();
        let probe = thread::spawn(move || {
            Python::attach(|py| {
                let _ = py.None();
            });
            probe_tx.send(()).unwrap();
        });
        probe_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("another Python thread could not acquire the GIL while SQLite was blocked");
        drop(lock_connection);
        drop(locking_db);
        caller.join().unwrap();
        probe.join().unwrap();
    }
}
