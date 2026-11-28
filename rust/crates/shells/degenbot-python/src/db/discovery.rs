//! `PyO3` seam for the pool discovery row inputs and the exchange configuration
//! writers.
//!
//! The row inputs ([`PyV2PoolRowInput`] / [`PyV3PoolRowInput`] /
//! [`PyV4PoolRowInput`]) are the Python constructor surface over the core's
//! `*PoolRowInput` structs; the pool-updater shells build them and hand them to
//! [`crate::db::pool_chunk`], whose doors write rows and the exchange cursor as
//! one atomic backfill chunk. Exchange and pool-manager configuration
//! ([`db_upsert_exchange`] / [`db_set_exchange_active`] /
//! [`db_upsert_pool_manager`]) stays here: those rows are configuration, not a
//! projection chunk.

use std::path::PathBuf;

use alloy::primitives::Address;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

use crate::address_utils::parse_address;
use crate::db::db_err_to_py;
use crate::db::pool_read::{PyExchangeRow, PyPoolManagerRow};

/// One V2 pool-row to upsert — the Python constructor surface over
/// [`degenbot_db::V2PoolRowInput`]: the `(address, token0_address,
/// token1_address, fee_token0, fee_token1, stable)` tuple. The Python
/// `update_v2_pools` shell decodes the `PoolCreated` event + builds these
/// records; the `Rust` core get-or-create's the tokens + inserts the
/// polymorphic base `pools` row + the subclass detail row. `stable` is `None`
/// for all V2 families except `Aerodrome` (the sole V2 subclass with a
/// `stable` column).
///
/// The pyclass IS the core row (a newtype over it), so the core struct is the
/// one place the field list is declared and this seam cannot drift from it.
/// The constructor is the only place a Python hex string becomes an [`Address`]
/// ([`parse_address`] rejects a malformed address AT CONSTRUCTION with
/// `ValueError`, instead of per-field at upsert time).
#[pyclass(name = "V2PoolRowInput", module = "degenbot._ffi.db")]
pub struct PyV2PoolRowInput(degenbot_db::V2PoolRowInput);

impl PyV2PoolRowInput {
    /// Copy the carried core row out — the writer takes `&[V2PoolRowInput]` and
    /// each batch owns its rows.
    pub(crate) fn to_core(&self) -> degenbot_db::V2PoolRowInput {
        self.0.clone()
    }
}

#[pymethods]
impl PyV2PoolRowInput {
    #[expect(
        clippy::needless_pass_by_value,
        reason = "PyO3 constructor boundary takes ownership; FFI signature is fixed"
    )]
    #[new]
    #[pyo3(signature = (address, token0_address, token1_address, fee_token0, fee_token1, stable=None))]
    fn new(
        address: String,
        token0_address: String,
        token1_address: String,
        fee_token0: i64,
        fee_token1: i64,
        stable: Option<bool>,
    ) -> PyResult<Self> {
        Ok(Self(degenbot_db::V2PoolRowInput {
            address: parse_address(&address)?,
            token0_address: parse_address(&token0_address)?,
            token1_address: parse_address(&token1_address)?,
            fee_token0,
            fee_token1,
            stable,
        }))
    }
}

/// One V3 pool-row to upsert — the Python constructor surface over
/// [`degenbot_db::V3PoolRowInput`], same newtype shape as
/// [`PyV2PoolRowInput`].
#[pyclass(name = "V3PoolRowInput", module = "degenbot._ffi.db")]
pub struct PyV3PoolRowInput(degenbot_db::V3PoolRowInput);

impl PyV3PoolRowInput {
    /// Copy the carried core row out (see [`PyV2PoolRowInput::to_core`]).
    pub(crate) fn to_core(&self) -> degenbot_db::V3PoolRowInput {
        self.0.clone()
    }
}

#[pymethods]
impl PyV3PoolRowInput {
    #[expect(
        clippy::needless_pass_by_value,
        reason = "PyO3 constructor boundary takes ownership; FFI signature is fixed"
    )]
    #[new]
    fn new(
        address: String,
        token0_address: String,
        token1_address: String,
        fee: i64,
        tick_spacing: i64,
    ) -> PyResult<Self> {
        Ok(Self(degenbot_db::V3PoolRowInput {
            address: parse_address(&address)?,
            token0_address: parse_address(&token0_address)?,
            token1_address: parse_address(&token1_address)?,
            fee,
            tick_spacing,
        }))
    }
}

/// One V4 pool-row to upsert — the Python constructor surface over
/// [`degenbot_db::V4PoolRowInput`], same newtype shape as
/// [`PyV2PoolRowInput`]. `pool_hash` stays the core's `0x`-prefixed hex
/// `String`: the `uniswap_v4_pools.pool_hash` column is a hex `VARCHAR`, not a
/// blob, and the graph's V4 lookup hands the same string to `PathStep.hash`.
/// The `pool_id` / `manager_id` is resolved inside the `Rust` core from the
/// passed `pool_manager_address` (one `SELECT` per batch).
#[pyclass(name = "V4PoolRowInput", module = "degenbot._ffi.db")]
pub struct PyV4PoolRowInput(degenbot_db::V4PoolRowInput);

impl PyV4PoolRowInput {
    /// Copy the carried core row out (see [`PyV2PoolRowInput::to_core`]).
    pub(crate) fn to_core(&self) -> degenbot_db::V4PoolRowInput {
        self.0.clone()
    }
}

#[pymethods]
impl PyV4PoolRowInput {
    #[expect(
        clippy::needless_pass_by_value,
        reason = "PyO3 constructor boundary takes ownership; FFI signature is fixed"
    )]
    #[new]
    fn new(
        pool_hash: String,
        hooks: String,
        currency0_address: String,
        currency1_address: String,
        fee: i64,
        tick_spacing: i64,
    ) -> PyResult<Self> {
        Ok(Self(degenbot_db::V4PoolRowInput {
            pool_hash,
            hooks: parse_address(&hooks)?,
            currency0_address: parse_address(&currency0_address)?,
            currency1_address: parse_address(&currency1_address)?,
            fee,
            tick_spacing,
        }))
    }
}

/// `degenbot._ffi.db.db_upsert_exchange(database_path, chain_id, name, factory,
/// deployer) -> ExchangeRow`
///
/// Resolve an `exchanges` row by `(chain_id, name)`, inserting a new
/// `active=False`, `last_update_block=None` row if none exists (the substrate
/// the `exchange activate/deactivate` CLI delegates to for the get-or-create
/// step). If a row already exists it is returned UNCHANGED — `active` is NOT
/// touched here (flipping active is a separate concern, see
/// [`db_set_exchange_active`]). `exchanges` has no unique index on
/// `(chain_id, name)` so this uses an explicit SELECT-then-INSERT dedup. The
/// `factory` / `deployer` are stored EIP-55-checksummed. Raises `ValueError`
/// on a parse or DB failure.
#[pyfunction]
pub(crate) fn db_upsert_exchange(
    py: Python<'_>,
    database_path: &str,
    chain_id: i64,
    name: &str,
    factory: &str,
    deployer: Option<&str>,
) -> PyResult<Py<PyExchangeRow>> {
    let path = PathBuf::from(database_path);
    let factory = Address::parse_checksummed(factory, None)
        .map_err(|e| PyValueError::new_err(format!("bad factory address: {e}")))?;
    let deployer = deployer
        .map(|d| {
            Address::parse_checksummed(d, None)
                .map_err(|e| PyValueError::new_err(format!("bad deployer address: {e}")))
        })
        .transpose()?;
    let row = py.detach(|| {
        let (db, _state) =
            degenbot_db::DegenbotDb::open_for_writes(&path).map_err(|e| db_err_to_py(&e))?;
        db.upsert_exchange(chain_id, name, factory, deployer)
            .map_err(|e| db_err_to_py(&e))
    })?;
    Py::new(py, PyExchangeRow::from(row))
}

/// `degenbot._ffi.db.db_set_exchange_active(database_path, exchange_id, active)
/// -> None`
///
/// Flip an `exchanges` row's `active` flag by id — the activate/deactivate
/// primitive the `exchange activate` / `exchange deactivate` CLI commands
/// delegate to (the Python trajectory's `exchange.active = True/False;
/// session.commit()`). Raises `ValueError` (a not-found error surfaced from
/// [`degenbot_db::DbError::MissingRow`]) if no row matches `exchange_id`.
#[pyfunction]
pub(crate) fn db_set_exchange_active(
    py: Python<'_>,
    database_path: &str,
    exchange_id: i64,
    active: bool,
) -> PyResult<()> {
    let path = PathBuf::from(database_path);
    py.detach(|| {
        let (db, _state) =
            degenbot_db::DegenbotDb::open_for_writes(&path).map_err(|e| db_err_to_py(&e))?;
        db.set_exchange_active(exchange_id, active)
            .map_err(|e| db_err_to_py(&e))
    })
}

/// `degenbot._ffi.db.db_upsert_pool_manager(database_path, address, chain, kind,
/// state_view, exchange_id) -> PoolManagerRow`
///
/// Upsert a `pool_managers` row by `(address, chain)` (the get-or-create
/// substrate for the V4 manager row the `exchange activate uniswap_v4` CLI
/// creates). `pool_managers` HAS the unique index on `(address, chain)` so this
/// uses `INSERT … ON CONFLICT … RETURNING` — idempotent: re-calling with a
/// changed `state_view` updates the row in place (same id), re-calling
/// identical leaves it unchanged. `address` / `state_view` are stored
/// EIP-55-checksummed. Raises `ValueError` on a parse or DB failure.
#[pyfunction]
pub(crate) fn db_upsert_pool_manager(
    py: Python<'_>,
    database_path: &str,
    address: &str,
    chain: i64,
    kind: &str,
    state_view: Option<&str>,
    exchange_id: i64,
) -> PyResult<Py<PyPoolManagerRow>> {
    let path = PathBuf::from(database_path);
    let address = Address::parse_checksummed(address, None)
        .map_err(|e| PyValueError::new_err(format!("bad pool manager address: {e}")))?;
    let state_view = state_view
        .map(|sv| {
            Address::parse_checksummed(sv, None)
                .map_err(|e| PyValueError::new_err(format!("bad state_view address: {e}")))
        })
        .transpose()?;
    let row = py.detach(|| {
        let (db, _state) =
            degenbot_db::DegenbotDb::open_for_writes(&path).map_err(|e| db_err_to_py(&e))?;
        db.upsert_pool_manager(address, chain, kind, state_view, exchange_id)
            .map_err(|e| db_err_to_py(&e))
    })?;
    Py::new(py, PyPoolManagerRow::from(row))
}
