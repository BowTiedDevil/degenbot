//! `PyO3` seam for the exchange and pool-manager configuration capability.
//!
//! [`PyExchangeConfigWriter`] is the Python face of
//! [`degenbot_db::ExchangeConfigWriter`]: one owned write handle under shared
//! maintenance participation for the object's lifetime, and three operations over
//! the rows that decide whether a pool projection can run. There is no
//! free-function door beside it — a caller that writes configuration owns the
//! capability, and the capability is what an exclusive maintenance operation
//! refuses.
//!
//! The operations mirror the core's exactly, each in one transaction: get-or-create
//! an exchange at its `cold_boot` start, activate or deactivate it (refusing an
//! ambiguous stored cursor instead of guessing one), and upsert a `pool_managers`
//! row whose exchange must live on the manager's chain.
//!
//! `py.detach()` wraps every call (no `GIL` held during the database work). No row
//! type is re-declared here: [`PyExchangeRow`] / [`PyPoolManagerRow`] are the
//! same shapes the read seam returns, so a writer's answer and a reader's answer
//! cannot diverge.

use std::path::PathBuf;

use alloy::primitives::Address;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

use crate::db::db_err_to_py;
use crate::db::pool_read::{PyExchangeRow, PyPoolManagerRow};

/// Parse a configuration address, refusing a malformed one at the boundary with
/// the EIP-55 checksum a stored row will carry.
fn config_address(value: &str, field: &str) -> PyResult<Address> {
    Address::parse_checksummed(value, None)
        .map_err(|error| PyValueError::new_err(format!("bad {field} address: {error}")))
}

/// `degenbot._ffi.db.ExchangeConfigWriter(database_path)`
///
/// The exchange/pool-manager configuration capability over one database file. It
/// holds shared maintenance participation for its lifetime: an exclusive
/// maintenance operation (reset, heal, compact, cutover, upgrade) raises
/// `ValueError` while it lives, and opening it raises `ValueError` while one runs.
/// Raises `ValueError` for a file this binary will not write.
#[pyclass(name = "ExchangeConfigWriter", module = "degenbot._ffi.db")]
pub struct PyExchangeConfigWriter {
    writer: degenbot_db::ExchangeConfigWriter,
}

#[pymethods]
impl PyExchangeConfigWriter {
    #[new]
    fn new(database_path: &str) -> PyResult<Self> {
        let path = PathBuf::from(database_path);
        let writer =
            degenbot_db::ExchangeConfigWriter::open(&path).map_err(|error| db_err_to_py(&error))?;
        Ok(Self { writer })
    }

    /// `upsert_exchange(chain_id, name, factory, deployer) -> ExchangeRow`
    ///
    /// Get-or-create an `exchanges` row by `(chain_id, name)`. A new row is
    /// `active=False`, `last_update_block=None`, and `cursor_origin='cold_boot'`:
    /// an exchange that processed nothing is resumable from block 1 by
    /// construction. An existing row comes back unchanged. Raises `ValueError` on
    /// a parse or database failure.
    fn upsert_exchange(
        &self,
        py: Python<'_>,
        chain_id: i64,
        name: &str,
        factory: &str,
        deployer: Option<&str>,
    ) -> PyResult<Py<PyExchangeRow>> {
        let factory = config_address(factory, "factory")?;
        let deployer = deployer
            .map(|value| config_address(value, "deployer"))
            .transpose()?;
        let row = py
            .detach(|| {
                self.writer
                    .upsert_exchange(chain_id, name, factory, deployer)
            })
            .map_err(|error| db_err_to_py(&error))?;
        Py::new(py, PyExchangeRow::from(row))
    }

    /// `set_exchange_active(exchange_id, active) -> None`
    ///
    /// Activate or deactivate an `exchanges` row by id. Activation leaves the
    /// stored cursor resumable — accepting a `cold_boot` start or exact
    /// `forward` progress, stamping `cold_boot` on a row that never claimed
    /// anything — and raises `ValueError` for ambiguous or inconsistent progress
    /// instead of resetting it. Deactivation clears the flag alone and preserves
    /// every cursor. Raises `ValueError` for a missing id.
    fn set_exchange_active(&self, py: Python<'_>, exchange_id: i64, active: bool) -> PyResult<()> {
        py.detach(|| self.writer.set_exchange_active(exchange_id, active))
            .map_err(|error| db_err_to_py(&error))
    }

    /// `upsert_pool_manager(address, chain, kind, state_view, exchange_id) ->
    /// PoolManagerRow`
    ///
    /// Upsert a `pool_managers` row by `(address, chain)` — idempotent, updating
    /// `kind` / `state_view` / `exchange_id` in place. `exchange_id` must name an
    /// exchange on `chain`: a missing exchange or one on another chain raises
    /// `ValueError` and writes no manager row.
    fn upsert_pool_manager(
        &self,
        py: Python<'_>,
        address: &str,
        chain: i64,
        kind: &str,
        state_view: Option<&str>,
        exchange_id: i64,
    ) -> PyResult<Py<PyPoolManagerRow>> {
        let address = config_address(address, "pool manager")?;
        let state_view = state_view
            .map(|value| config_address(value, "state_view"))
            .transpose()?;
        let row = py
            .detach(|| {
                self.writer
                    .upsert_pool_manager(address, chain, kind, state_view, exchange_id)
            })
            .map_err(|error| db_err_to_py(&error))?;
        Py::new(py, PyPoolManagerRow::from(row))
    }
}
