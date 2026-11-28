//! `PyO3` seam for the Aave V3 position reads.
//!
//! A thin `#[pyclass]` `PyDatabasePositionQuery` (Python-visible name
//! `DatabasePositionQuery`) owning one read handle over a degenbot `SQLite` DB
//! file and one injected chain observation, exposing the two coherent Aave
//! aggregates (`degenbot_db::read_session` `AaveMarketSnapshot` /
//! `AaveAccountSnapshot`, ADR-112 D4).
//!
//! The observation is acquired ONCE, from the production adapter the M1.7a
//! factory builds over `rpc_url`, before the database is opened: no RPC runs
//! inside a `SQLite` transaction, and a query's short-lived `Observe` sessions
//! reuse that one observation instead of minting one per method. A build with
//! no `aave-updater` has no adapter to inject and refuses loudly instead of
//! fabricating a chain head.
//!
//! The core owns the joinedload graph materialization; these extract args,
//! release the GIL via `py.detach()` for the `SQLite` I/O, and wrap the
//! aggregates into Python `dict`s whose keys match the Python
//! `UserRecord` / `CollateralPositionRecord` / `DebtPositionRecord` field
//! names. No business logic (three-layer architecture, ADR-005).
//!
//! The Python `src/degenbot/aave/analysis/orchestrator.py::DatabasePositionQuery`
//! class is a delegating shell over this seam.

use std::path::PathBuf;

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

#[cfg(feature = "aave-updater")]
use crate::aave_observation::{aave_observation_adapter, AaveObservationAdapter};
use crate::conversion::alloy::u256_to_py;
use crate::db::db_open_err_to_py;
use degenbot_db::aave::{AaveCollateralPositionRecord, AaveDebtPositionRecord, AaveUserRecord};
use degenbot_db::read_session::{
    AaveAccountSnapshot, AaveMarketSnapshot, Observation, Observe, ReadError, ReadSession,
};
use degenbot_db::sync::identity::ProjectionId;
use degenbot_db::DegenbotDb;

/// A read-only Aave V3 position-query handle over a degenbot `SQLite` DB file.
///
/// Opens its own connection (WAL, `query_only=on`) from `database_path` and
/// holds the one observation its aggregate doors are read against; the Python
/// `DatabasePositionQuery` shell constructs one per query and delegates every
/// read to it.
#[pyclass(name = "DatabasePositionQuery", frozen, module = "degenbot._ffi.db")]
pub struct PyDatabasePositionQuery {
    db: DegenbotDb,
    database: PathBuf,
    observation: Observation,
}

#[pymethods]
impl PyDatabasePositionQuery {
    /// Open a `query_only` read handle over `database_path`, with one chain
    /// observation acquired over `rpc_url`.
    ///
    /// The observation is taken before the database is opened, so no `SQLite`
    /// connection exists while the endpoint is read.
    ///
    /// Raises:
    ///     `ValueError`: On an observation-adapter or observation-acquisition
    ///         failure, or on a connection / PRAGMA / schema-gate failure.
    #[new]
    #[pyo3(signature = (database_path, rpc_url))]
    fn new(py: Python<'_>, database_path: &str, rpc_url: &str) -> PyResult<Self> {
        let observation = acquire_observation(py, rpc_url)?;
        let database = PathBuf::from(database_path);
        let (db, _state) =
            DegenbotDb::open(&database).map_err(|e| db_open_err_to_py(&database, &e))?;
        Ok(Self {
            db,
            database,
            observation,
        })
    }

    /// `get_market_snapshot(market_id: int, limit: int | None = None) -> dict` —
    /// the market's whole read population from one `Observe` session.
    ///
    /// Keys: `users_with_debt` (one dict per user holding debt: `id`,
    /// `address`, `market_id`, `e_mode`, `is_isolation_mode`,
    /// `isolation_mode_debt`, `isolation_debt_ceiling`), `oracle_address`
    /// (`str | None`), and `asset_addresses` (`list[str]`, deduplicated and
    /// sorted).
    #[pyo3(signature = (market_id, limit=None))]
    fn get_market_snapshot<'py>(
        &self,
        py: Python<'py>,
        market_id: i64,
        limit: Option<i64>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let snapshot = py
            .detach(|| self.aave_market_snapshot(market_id, limit))
            .map_err(|error| read_err_to_py(&error))?;
        market_snapshot_to_py(py, &snapshot)
    }

    /// `get_account(market_id: int, user_id: int) -> dict | None` — one
    /// account's whole read from one `Observe` session.
    ///
    /// Keys: `user` (`id`, `address`, `market_id`, `e_mode`,
    /// `is_isolation_mode`, `isolation_mode_debt`, `isolation_debt_ceiling`),
    /// `collateral` (`asset_id`, `balance`, `underlying_address`,
    /// `underlying_symbol`, `liquidity_index`, `e_mode_category_id`,
    /// `asset_lt`, `asset_ltv`, `emode_lt`, `emode_ltv`), `debt`
    /// (`asset_id`, `balance`, `underlying_address`, `underlying_symbol`,
    /// `borrow_index`, `e_mode_category_id`), and `collateral_config`
    /// (`dict[int, bool]`).
    ///
    /// `None` when `market_id` holds no such account — a user id belonging to
    /// another market on the same database misses rather than reading that
    /// market's positions.
    fn get_account<'py>(
        &self,
        py: Python<'py>,
        market_id: i64,
        user_id: i64,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let account = py
            .detach(|| self.aave_account(market_id, user_id))
            .map_err(|error| read_err_to_py(&error))?;
        account
            .as_ref()
            .map(|account| account_snapshot_to_py(py, account))
            .transpose()
    }
}

impl PyDatabasePositionQuery {
    fn aave_market_snapshot(
        &self,
        market_id: i64,
        limit: Option<i64>,
    ) -> Result<AaveMarketSnapshot, ReadError> {
        self.observe(market_id, |session| session.aave_market_snapshot(limit))
    }

    fn aave_account(
        &self,
        market_id: i64,
        user_id: i64,
    ) -> Result<Option<AaveAccountSnapshot>, ReadError> {
        self.observe(market_id, |session| session.aave_account(user_id))
    }

    /// One `Observe` session over `market_id`'s projection, read against the
    /// observation this handle acquired at construction.
    fn observe<R>(
        &self,
        market_id: i64,
        read: impl FnOnce(&ReadSession<'_, Observe>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError> {
        let scope = ProjectionId::aave_market(&self.database, market_id)?;
        self.db.observe(&scope, self.observation, read)
    }
}

/// Acquire the one observation a query reads against, from the production
/// adapter the factory builds over `rpc_url`.
///
/// # Errors
///
/// `ValueError` carrying the adapter's or the observation's own message.
#[cfg(feature = "aave-updater")]
fn acquire_observation(py: Python<'_>, rpc_url: &str) -> PyResult<Observation> {
    match aave_observation_adapter(rpc_url)
        .map_err(|error| PyValueError::new_err(error.to_string()))?
    {
        AaveObservationAdapter::Available(provider) => py
            .detach(|| crate::provider_seam::drive(Observation::acquire(&provider)))
            .map_err(|error| PyValueError::new_err(error.to_string())),
        AaveObservationAdapter::ObservationUnavailable => Err(no_observation_provider()),
    }
}

/// The `aave-updater`-less build's answer: there is no adapter to inject, and
/// nothing is dialed to find that out. A fabricated chain head is never a
/// fallback.
///
/// # Errors
///
/// Always `ValueError`: this build holds no chain observation at all.
#[cfg(not(feature = "aave-updater"))]
fn acquire_observation(_py: Python<'_>, _rpc_url: &str) -> PyResult<Observation> {
    Err(no_observation_provider())
}

/// The refusal a build with no observation provider raises.
fn no_observation_provider() -> PyErr {
    PyValueError::new_err(
        "the Aave position query requires a chain observation, and this build carries no Aave \
         observation provider (the `aave-updater` feature is off)",
    )
}

/// Map a read-session failure to a Python exception, silently keeping the
/// refusal's own text.
fn read_err_to_py(error: &ReadError) -> PyErr {
    PyValueError::new_err(error.to_string())
}

/// Build the Python dict mirroring an `AaveMarketSnapshot`.
fn market_snapshot_to_py<'py>(
    py: Python<'py>,
    snapshot: &AaveMarketSnapshot,
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    let users = PyList::empty(py);
    for user in snapshot.users_with_debt() {
        users.append(user_record_to_py(py, user)?)?;
    }
    d.set_item("users_with_debt", users)?;
    match snapshot.oracle_address() {
        Some(address) => d.set_item("oracle_address", address)?,
        None => d.set_item("oracle_address", py.None())?,
    }
    d.set_item("asset_addresses", snapshot.asset_addresses().to_vec())?;
    Ok(d)
}

/// Build the Python dict mirroring an `AaveAccountSnapshot`.
fn account_snapshot_to_py<'py>(
    py: Python<'py>,
    account: &AaveAccountSnapshot,
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("user", user_record_to_py(py, account.user())?)?;
    let collateral = PyList::empty(py);
    for position in account.collateral_positions() {
        collateral.append(collateral_record_to_py(py, position)?)?;
    }
    d.set_item("collateral", collateral)?;
    let debt = PyList::empty(py);
    for position in account.debt_positions() {
        debt.append(debt_record_to_py(py, position)?)?;
    }
    d.set_item("debt", debt)?;
    let config = PyDict::new(py);
    for (asset_id, enabled) in account.collateral_config() {
        config.set_item(asset_id, enabled)?;
    }
    d.set_item("collateral_config", config)?;
    Ok(d)
}

/// Build the Python dict mirroring `UserRecord`.
fn user_record_to_py<'py>(py: Python<'py>, r: &AaveUserRecord) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("id", r.id)?;
    d.set_item("address", r.address.clone())?;
    d.set_item("market_id", r.market_id)?;
    d.set_item("e_mode", r.e_mode)?;
    d.set_item("is_isolation_mode", r.is_isolation_mode)?;
    d.set_item(
        "isolation_mode_debt",
        u256_to_py(py, &r.isolation_mode_debt)?,
    )?;
    match r.isolation_debt_ceiling {
        Some(ref v) => d.set_item("isolation_debt_ceiling", u256_to_py(py, v)?)?,
        None => d.set_item("isolation_debt_ceiling", py.None())?,
    }
    Ok(d)
}

/// Build the Python dict mirroring `CollateralPositionRecord`.
fn collateral_record_to_py<'py>(
    py: Python<'py>,
    r: &AaveCollateralPositionRecord,
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("asset_id", r.asset_id)?;
    d.set_item("balance", u256_to_py(py, &r.balance)?)?;
    d.set_item("underlying_address", r.underlying_address.clone())?;
    match &r.underlying_symbol {
        Some(s) => d.set_item("underlying_symbol", s.clone())?,
        None => d.set_item("underlying_symbol", py.None())?,
    }
    d.set_item("liquidity_index", u256_to_py(py, &r.liquidity_index)?)?;
    match r.e_mode_category_id {
        Some(v) => d.set_item("e_mode_category_id", v)?,
        None => d.set_item("e_mode_category_id", py.None())?,
    }
    d.set_item("asset_lt", r.asset_lt)?;
    d.set_item("asset_ltv", r.asset_ltv)?;
    match r.emode_lt {
        Some(v) => d.set_item("emode_lt", v)?,
        None => d.set_item("emode_lt", py.None())?,
    }
    match r.emode_ltv {
        Some(v) => d.set_item("emode_ltv", v)?,
        None => d.set_item("emode_ltv", py.None())?,
    }
    Ok(d)
}

/// Build the Python dict mirroring `DebtPositionRecord`.
fn debt_record_to_py<'py>(
    py: Python<'py>,
    r: &AaveDebtPositionRecord,
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("asset_id", r.asset_id)?;
    d.set_item("balance", u256_to_py(py, &r.balance)?)?;
    d.set_item("underlying_address", r.underlying_address.clone())?;
    match &r.underlying_symbol {
        Some(s) => d.set_item("underlying_symbol", s.clone())?,
        None => d.set_item("underlying_symbol", py.None())?,
    }
    d.set_item("borrow_index", u256_to_py(py, &r.borrow_index)?)?;
    match r.e_mode_category_id {
        Some(v) => d.set_item("e_mode_category_id", v)?,
        None => d.set_item("e_mode_category_id", py.None())?,
    }
    Ok(d)
}
