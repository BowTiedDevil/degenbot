//! `PyO3` seam for the exchange and pool-manager configuration capability.
//!
//! [`PyExchangeConfigWriter`] is the Python face of
//! [`degenbot_db::ExchangeConfigWriter`]: one owned write handle under shared
//! maintenance participation for the object's lifetime, and the operations over
//! the rows that decide whether a pool projection can run. There is no
//! free-function door beside it — a caller that writes configuration owns the
//! capability, and the capability is what an exclusive maintenance operation
//! refuses.
//!
//! The atomic doors mirror the core's exactly, each in ONE transaction:
//! [`activate`](PyExchangeConfigWriter::activate) takes an
//! [`ExchangeActivationSeed`] and lands the get-or-create, the cursor-state-machine
//! activation, and the V4 `pool_managers` row together, while
//! [`deactivate_named`](PyExchangeConfigWriter::deactivate_named) holds the read
//! that decides and the flag it clears. Both answer in Pythonic typed outcomes —
//! [`ExchangeActivation`] and [`ExchangeDeactivation`] — so a caller reads what
//! happened instead of inferring it from a silent return.
//!
//! The independently meaningful primitives stay beside them:
//! [`upsert_exchange`](PyExchangeConfigWriter::upsert_exchange) pre-registers an
//! inactive exchange (and hands back the row), and
//! [`upsert_pool_manager`](PyExchangeConfigWriter::upsert_pool_manager) is the
//! idempotent V4 topology write and the explicit repair path for a manager row an
//! already-active activation deliberately did not touch.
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

/// `degenbot._ffi.db.PoolManagerRegistration(address, state_view)`
///
/// The Python constructor surface over
/// [`degenbot_db::PoolManagerRegistration`]: the V4 `PoolManager` / `StateView`
/// singleton pair one activation registers beside its exchange row. Both are
/// deployment facts the caller's registry states; this seam reads no registry
/// and infers no address. Raises `ValueError` for a malformed address.
#[pyclass(name = "PoolManagerRegistration", module = "degenbot._ffi.db")]
pub struct PyPoolManagerRegistration(degenbot_db::PoolManagerRegistration);

#[pymethods]
impl PyPoolManagerRegistration {
    #[expect(
        clippy::needless_pass_by_value,
        reason = "PyO3 constructor boundary takes ownership; FFI signature is fixed"
    )]
    #[new]
    fn new(address: String, state_view: String) -> PyResult<Self> {
        Ok(Self(degenbot_db::PoolManagerRegistration {
            address: config_address(&address, "pool manager")?,
            state_view: config_address(&state_view, "state_view")?,
        }))
    }
}

/// `degenbot._ffi.db.ExchangeActivationSeed(chain_id, name, factory,
/// deployer=None, pool_manager=None)`
///
/// The identity and V4 manager one activation states — the Python constructor
/// surface over [`degenbot_db::ExchangeActivationSeed`]. Every field is the
/// deployment's own fact, stated by the caller; `deployer=None` means the
/// factory deployed itself, and `pool_manager=None` states a non-V4 exchange
/// with no manager row to register. Raises `ValueError` for a malformed
/// address.
#[pyclass(name = "ExchangeActivationSeed", module = "degenbot._ffi.db")]
pub struct PyExchangeActivationSeed {
    chain_id: i64,
    name: String,
    factory: Address,
    deployer: Option<Address>,
    pool_manager: Option<degenbot_db::PoolManagerRegistration>,
}

impl PyExchangeActivationSeed {
    /// The carried seed in the core's borrowing shape — the seam holds the
    /// owned fields so the core struct stays the one place the field list is
    /// declared.
    fn to_core(&self) -> degenbot_db::ExchangeActivationSeed<'_> {
        degenbot_db::ExchangeActivationSeed {
            chain_id: self.chain_id,
            name: &self.name,
            factory: self.factory,
            deployer: self.deployer,
            pool_manager: self.pool_manager,
        }
    }
}

#[pymethods]
impl PyExchangeActivationSeed {
    #[expect(
        clippy::needless_pass_by_value,
        reason = "PyO3 constructor boundary takes ownership; FFI signature is fixed"
    )]
    #[new]
    #[pyo3(signature = (chain_id, name, factory, deployer=None, pool_manager=None))]
    fn new(
        py: Python<'_>,
        chain_id: i64,
        name: String,
        factory: String,
        deployer: Option<String>,
        pool_manager: Option<Py<PyPoolManagerRegistration>>,
    ) -> PyResult<Self> {
        let factory = config_address(&factory, "factory")?;
        let deployer = deployer
            .map(|value| config_address(&value, "deployer"))
            .transpose()?;
        let pool_manager = pool_manager.map(|manager| manager.borrow(py).0);
        Ok(Self {
            chain_id,
            name,
            factory,
            deployer,
            pool_manager,
        })
    }
}

/// `degenbot._ffi.db.ExchangeActivation`
///
/// What one activation found and did: the `exchanges.id` it resolved, and
/// whether the row was already active — in which case nothing was written at
/// all, the supplied manager row included. A re-stated activation is not a
/// manager repair; `upsert_pool_manager` is.
#[pyclass(name = "ExchangeActivation", module = "degenbot._ffi.db")]
pub struct PyExchangeActivation {
    exchange_id: i64,
    already_active: bool,
}

impl From<degenbot_db::ExchangeActivation> for PyExchangeActivation {
    fn from(activation: degenbot_db::ExchangeActivation) -> Self {
        Self {
            exchange_id: activation.exchange_id,
            already_active: activation.already_active,
        }
    }
}

#[pymethods]
impl PyExchangeActivation {
    /// The `exchanges.id` the activation resolved.
    #[getter]
    fn exchange_id(&self) -> i64 {
        self.exchange_id
    }

    /// `True` when the row was already active and nothing was written.
    #[getter]
    fn already_active(&self) -> bool {
        self.already_active
    }
}

/// `degenbot._ffi.db.ExchangeDeactivation`
///
/// What one named deactivation found and did. `kind` is the arm tag —
/// `"no_entry"` (this chain holds no such name; nothing was written),
/// `"already_inactive"` (the flag did not move), or `"deactivated"` (the flag was
/// cleared) — and `exchange_id` is the `exchanges.id` it resolved, `None` only
/// for `"no_entry"`. Deactivation moves the flag alone: every stored cursor,
/// including an ambiguous one left for an administrative reset, is preserved.
#[pyclass(name = "ExchangeDeactivation", module = "degenbot._ffi.db")]
pub struct PyExchangeDeactivation {
    kind: &'static str,
    exchange_id: Option<i64>,
}

impl From<degenbot_db::ExchangeDeactivation> for PyExchangeDeactivation {
    fn from(outcome: degenbot_db::ExchangeDeactivation) -> Self {
        let (kind, exchange_id) = match outcome {
            degenbot_db::ExchangeDeactivation::NoEntry => ("no_entry", None),
            degenbot_db::ExchangeDeactivation::AlreadyInactive { exchange_id } => {
                ("already_inactive", Some(exchange_id))
            }
            degenbot_db::ExchangeDeactivation::Deactivated { exchange_id } => {
                ("deactivated", Some(exchange_id))
            }
        };
        Self { kind, exchange_id }
    }
}

#[pymethods]
impl PyExchangeDeactivation {
    /// `"no_entry"` | `"already_inactive"` | `"deactivated"` — the arm tag.
    #[getter]
    fn kind(&self) -> &'static str {
        self.kind
    }

    /// The resolved `exchanges.id`; `None` only for `"no_entry"`.
    #[getter]
    fn exchange_id(&self) -> Option<i64> {
        self.exchange_id
    }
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
    /// Get-or-create an `exchanges` row by `(chain_id, name)` — the independently
    /// meaningful operation that pre-registers an INACTIVE exchange. A new row is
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
    /// Activate or deactivate an `exchanges` row by id — the id-keyed door beside
    /// the atomic `activate` / `deactivate_named`, which register and report in one
    /// transaction. Activation leaves the stored cursor resumable — accepting a
    /// `cold_boot` start or exact `forward` progress, stamping `cold_boot` on a row
    /// that never claimed anything — and raises `ValueError` for ambiguous or
    /// inconsistent progress instead of resetting it. Deactivation clears the flag
    /// alone and preserves every cursor. Raises `ValueError` for a missing id.
    fn set_exchange_active(&self, py: Python<'_>, exchange_id: i64, active: bool) -> PyResult<()> {
        py.detach(|| self.writer.set_exchange_active(exchange_id, active))
            .map_err(|error| db_err_to_py(&error))
    }

    /// `activate(seed) -> ExchangeActivation`
    ///
    /// Get-or-create the exchange `seed` names, activate it, and register its V4
    /// `pool_managers` row — ONE transaction over all three. Activation leaves the
    /// stored cursor resumable — accepting a `cold_boot` start or exact `forward`
    /// progress, stamping `cold_boot` on a row that never claimed anything — and
    /// raises `ValueError` for ambiguous or inconsistent progress instead of
    /// resetting it. A refused activation or an unregisterable manager row writes
    /// NOTHING: no exchange row, no activation, no manager row.
    ///
    /// An already-active row writes nothing at all and reports
    /// `already_active=True`, the supplied manager row included: a re-stated
    /// activation is not a manager repair. Use `upsert_pool_manager` to register
    /// or repair the topology of an exchange that is already active.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "PyO3 FFI boundary takes the pyclass handle by value; the callable \
                  signature is fixed"
    )]
    fn activate(
        &self,
        py: Python<'_>,
        seed: Py<PyExchangeActivationSeed>,
    ) -> PyResult<Py<PyExchangeActivation>> {
        let seed = seed.borrow(py);
        let seed = seed.to_core();
        let activation = py
            .detach(|| self.writer.activate(&seed))
            .map_err(|error| db_err_to_py(&error))?;
        Py::new(py, PyExchangeActivation::from(activation))
    }

    /// `deactivate_named(chain_id, name) -> ExchangeDeactivation`
    ///
    /// Clear the `active` flag of this chain's exchange stored under `name`, in
    /// ONE transaction over the read that decides and the write that flips. A
    /// name this chain does not hold reports `kind="no_entry"`, and a row that is
    /// already inactive reports `kind="already_inactive"`; both write nothing.
    /// Deactivation moves the flag alone and preserves every stored cursor.
    /// Raises `ValueError` on a database failure.
    fn deactivate_named(
        &self,
        py: Python<'_>,
        chain_id: i64,
        name: &str,
    ) -> PyResult<Py<PyExchangeDeactivation>> {
        let outcome = py
            .detach(|| self.writer.deactivate_named(chain_id, name))
            .map_err(|error| db_err_to_py(&error))?;
        Py::new(py, PyExchangeDeactivation::from(outcome))
    }

    /// `upsert_pool_manager(address, chain, kind, state_view, exchange_id) ->
    /// PoolManagerRow`
    ///
    /// Upsert a `pool_managers` row by `(address, chain)` — idempotent, updating
    /// `kind` / `state_view` / `exchange_id` in place. This is the independent V4
    /// topology write AND the explicit repair path for a manager row an
    /// already-active `activate` deliberately left alone. `exchange_id` must name
    /// an exchange on `chain`: a missing exchange or one on another chain raises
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
