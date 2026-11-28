//! `PyO3` seam for the V3/V4 pool snapshots — a thin `#[pyclass]`
//! `PyDatabaseSnapshot` holding a [`DegenbotDb`] read handle, one injected
//! chain observation, and the identity of the database it reads, exposing the
//! two coherent chain-family aggregates of `degenbot_db::read_session`
//! (ADR-112 D4; M1.7e).
//!
//! A pool read spans every pool-exchange writer scope on one chain, so the
//! session it opens is the read-only `PoolChainReadSession` (chain + family),
//! never a `ProjectionId`: no exchange id is invented and no synthetic writer
//! fence is claimed.
//!
//! The observation is acquired ONCE, from the shell's production observation
//! adapter over `rpc_url`, before the database is opened: no RPC runs inside a
//! `SQLite` transaction, and every later aggregate call reuses that one
//! observation instead of minting one per read. A build with no observation
//! adapter refuses loudly instead of fabricating a chain head.
//!
//! Two chain doors exist because two costs exist: `get_chain_snapshot_v3/v4`
//! answers the family's newest stamp and pool membership from the exchange and
//! membership tables alone, and `get_chain_liquidity_snapshot_v3/v4` is the one
//! door that scans every pool's tick map. A caller that only needs the clock or
//! the membership must never pay for the scan.
//!
//! The core owns the reads; these extract args, release the GIL via
//! `py.detach()` for the `SQLite` I/O, call core, and wrap results into the
//! Python shapes the shell's `DatabaseSnapshot` callers already read. The DB
//! stores no per-word bitmap (the `initialization_maps` tables are dropped), so
//! no `tick_bitmap` key is emitted. No business logic (three-layer
//! architecture, ADR-005).
//!
//! The Python `src/degenbot/uniswap/{v3,v4}_snapshot.py::DatabaseSnapshot`
//! classes are delegating shells over this seam.

use std::path::PathBuf;
use std::str::FromStr;

use alloy::primitives::{Address, B256};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PySet, PyString, PyTuple};

use crate::conversion::alloy::u256_to_py;
use crate::db::{db_open_err_to_py, read_err_to_py};
use degenbot_db::read::ExchangeFamily;
use degenbot_db::read_session::{
    Observation, PoolChainReadSession, PoolChainScope, PoolRef, ReadError,
};
use degenbot_db::snapshot::{LiquidityMap, PoolKey, TickMap};
use degenbot_db::{DegenbotDb, PoolChainLiquiditySnapshot, PoolChainSnapshot};

/// A read-only V3/V4 pool-snapshot handle over a degenbot `SQLite` DB file.
///
/// Opens its own connection (WAL, `query_only=on`) from `database_path` and
/// holds the one observation its chain-family sessions are read against; the
/// Python `DatabaseSnapshot` shells construct one per chain and delegate every
/// read to it.
#[pyclass(name = "DatabaseSnapshot", module = "degenbot._ffi.db")]
pub struct PyDatabaseSnapshot {
    db: DegenbotDb,
    database: PathBuf,
    chain_id: i64,
    observation: Observation,
}

#[pymethods]
impl PyDatabaseSnapshot {
    /// `PyDatabaseSnapshot(chain_id, database_path, rpc_url)`.
    ///
    /// The chain observation is acquired over `rpc_url` before the database is
    /// opened, so no `SQLite` connection exists while the endpoint is read.
    /// Raises `ValueError` if the observation cannot be acquired, or if the DB
    /// cannot be opened or has an unrecognized schema.
    #[new]
    #[pyo3(signature = (chain_id, database_path, rpc_url))]
    fn new(py: Python<'_>, chain_id: i64, database_path: &str, rpc_url: &str) -> PyResult<Self> {
        let observation = acquire_observation(py, rpc_url)?;
        let database = PathBuf::from(database_path);
        let (db, _state) =
            DegenbotDb::open(&database).map_err(|e| db_open_err_to_py(&database, &e))?;
        Ok(Self {
            db,
            database,
            chain_id,
            observation,
        })
    }

    /// V3 `get_pool_snapshot(pool_address)` → the pool's tick data plus its own
    /// `update_block`, or `None`.
    ///
    /// Keys: `tick_data` (`{tick: {"liquidity_gross": int, "liquidity_net":
    /// int}}`) and `update_block` (`int | None`, the block that pool's tick
    /// data is exact at). No `tick_bitmap` key (the DB stores no per-word
    /// bitmap).
    fn get_pool_snapshot_v3<'py>(
        &self,
        py: Python<'py>,
        pool_address: &str,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let pool = PoolRef::v3(parse_pool_address(pool_address)?);
        let snapshot = py
            .detach(|| self.observe(ExchangeFamily::V3, |session| session.pool_snapshot(&pool)))
            .map_err(|error| read_err_to_py(&error))?;
        snapshot
            .as_ref()
            .map(|snapshot| {
                build_pool_snapshot_py(py, snapshot.liquidity(), snapshot.update_block())
            })
            .transpose()
    }

    /// V4 `get_pool_snapshot(pool_manager, pool_id)` → the managed pool's tick
    /// data plus its own `update_block`, or `None`. `pool_id` may be `bytes`
    /// or a 0x-hex `str` (the pool hash).
    fn get_pool_snapshot_v4<'py>(
        &self,
        py: Python<'py>,
        pool_manager: &str,
        pool_id: &Bound<'_, PyAny>,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let manager = Address::parse_checksummed(pool_manager, None)
            .map_err(|e| PyValueError::new_err(format!("bad pool manager address: {e}")))?;
        let pool = PoolRef::v4(manager, extract_pool_hash(pool_id)?);
        let snapshot = py
            .detach(|| self.observe(ExchangeFamily::V4, |session| session.pool_snapshot(&pool)))
            .map_err(|error| read_err_to_py(&error))?;
        snapshot
            .as_ref()
            .map(|snapshot| {
                build_pool_snapshot_py(py, snapshot.liquidity(), snapshot.update_block())
            })
            .transpose()
    }

    /// V3 `get_chain_snapshot()` → `{"newest_block": int | None, "pools":
    /// set[str]}`, both from one read transaction. It reads no liquidity rows.
    fn get_chain_snapshot_v3<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let snapshot = py
            .detach(|| self.chain_snapshot(ExchangeFamily::V3))
            .map_err(|error| read_err_to_py(&error))?;
        build_chain_snapshot_py(py, &snapshot)
    }

    /// V4 `get_chain_snapshot()` → `{"newest_block": int | None, "pools":
    /// set[str]}` (the pool hashes), both from one read transaction. It reads no
    /// liquidity rows.
    fn get_chain_snapshot_v4<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let snapshot = py
            .detach(|| self.chain_snapshot(ExchangeFamily::V4))
            .map_err(|error| read_err_to_py(&error))?;
        build_chain_snapshot_py(py, &snapshot)
    }

    /// V3 `get_chain_liquidity_snapshot()` → `{"chain_id": int, "liquidity_maps":
    /// {pool_address: {tick: (gross, net)}}}`, from one read transaction. This is
    /// the bulk scan.
    fn get_chain_liquidity_snapshot_v3<'py>(
        &self,
        py: Python<'py>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let snapshot = py
            .detach(|| self.chain_liquidity_snapshot(ExchangeFamily::V3))
            .map_err(|error| read_err_to_py(&error))?;
        build_chain_liquidity_snapshot_py(py, &snapshot)
    }

    /// V4 `get_chain_liquidity_snapshot()` → `{"chain_id": int, "liquidity_maps":
    /// {(pool_manager, pool_hash): {tick: (gross, net)}}}`, from one read
    /// transaction. This is the bulk scan.
    fn get_chain_liquidity_snapshot_v4<'py>(
        &self,
        py: Python<'py>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let snapshot = py
            .detach(|| self.chain_liquidity_snapshot(ExchangeFamily::V4))
            .map_err(|error| read_err_to_py(&error))?;
        build_chain_liquidity_snapshot_py(py, &snapshot)
    }
}

impl PyDatabaseSnapshot {
    /// One chain-family read session over this handle's database, read against
    /// the observation acquired at construction.
    fn observe<R>(
        &self,
        family: ExchangeFamily,
        read: impl FnOnce(&PoolChainReadSession<'_>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError> {
        let scope = PoolChainScope::new(&self.database, self.chain_id, family)?;
        self.db.observe_pool_chain(&scope, self.observation, read)
    }

    /// The scope's cheap coherent pool metadata, through one session.
    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path cannot satisfy the door's late-bound session lifetime, so the \
                  closure states the call instead"
    )]
    fn chain_snapshot(&self, family: ExchangeFamily) -> Result<PoolChainSnapshot, ReadError> {
        self.observe(family, |session| session.chain_snapshot())
    }

    /// The scope's bulk coherent liquidity read, through one session: the one
    /// door that scans.
    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path cannot satisfy the door's late-bound session lifetime, so the \
                  closure states the call instead"
    )]
    fn chain_liquidity_snapshot(
        &self,
        family: ExchangeFamily,
    ) -> Result<PoolChainLiquiditySnapshot, ReadError> {
        self.observe(family, |session| session.chain_liquidity_snapshot())
    }
}

/// Acquire the one observation every chain-family session reads against, from
/// the shell's production observation adapter over `rpc_url`.
///
/// # Errors
///
/// `ValueError` carrying the adapter's or the observation's own message.
#[cfg(feature = "rpc")]
fn acquire_observation(py: Python<'_>, rpc_url: &str) -> PyResult<Observation> {
    match crate::chain_observation::chain_observation_adapter(rpc_url)
        .map_err(|error| PyValueError::new_err(error.to_string()))?
    {
        crate::chain_observation::ChainObservationAdapter::Available(provider) => py
            .detach(|| crate::provider_seam::drive(Observation::acquire(&provider)))
            .map_err(|error| PyValueError::new_err(error.to_string())),
    }
}

/// The `rpc`-less build's answer: there is no adapter to inject, and nothing is
/// dialed to find that out. A fabricated chain head is never a fallback.
///
/// # Errors
///
/// Always `ValueError`: this build holds no chain observation at all.
#[cfg(not(feature = "rpc"))]
fn acquire_observation(_py: Python<'_>, _rpc_url: &str) -> PyResult<Observation> {
    Err(no_observation_provider())
}

/// The refusal a build with no observation provider raises.
#[cfg(not(feature = "rpc"))]
fn no_observation_provider() -> PyErr {
    PyValueError::new_err(
        "the pool snapshot requires a chain observation, and this build carries no \
         observation provider (the `rpc` feature is off)",
    )
}

/// Parse a V3 pool address argument.
///
/// # Errors
///
/// `ValueError` when the string is not a checksummed address.
fn parse_pool_address(pool_address: &str) -> PyResult<Address> {
    Address::parse_checksummed(pool_address, None)
        .map_err(|e| PyValueError::new_err(format!("bad pool address: {e}")))
}

/// Extract a V4 `pool_hash` `B256` from a Python `bytes` or 0x-hex `str`.
fn extract_pool_hash(obj: &Bound<'_, PyAny>) -> PyResult<B256> {
    if let Ok(bytes) = obj.extract::<Vec<u8>>() {
        if bytes.len() == 32 {
            return Ok(B256::from_slice(&bytes));
        }
        return Err(PyValueError::new_err(format!(
            "pool_id bytes must be length 32, got {}",
            bytes.len()
        )));
    }
    if let Ok(s) = obj.extract::<String>() {
        return B256::from_str(&s)
            .map_err(|e| PyValueError::new_err(format!("bad pool_id hex: {e}")));
    }
    Err(PyValueError::new_err("pool_id must be bytes or 0x-hex str"))
}

/// Build one pool's Python snapshot dict: its tick data and its own update
/// stamp, the two halves of one coherent read.
fn build_pool_snapshot_py<'py>(
    py: Python<'py>,
    map: &LiquidityMap,
    update_block: Option<i64>,
) -> PyResult<Bound<'py, PyDict>> {
    let out = PyDict::new(py);
    let data = PyDict::new(py);
    for (tick, entry) in &map.tick_data {
        let inner = PyDict::new(py);
        inner.set_item("liquidity_gross", u256_to_py(py, &entry.liquidity_gross)?)?;
        inner.set_item("liquidity_net", entry.liquidity_net)?;
        data.set_item(*tick, inner)?;
    }
    out.set_item("tick_data", data)?;
    match update_block {
        Some(block) => out.set_item("update_block", block)?,
        None => out.set_item("update_block", py.None())?,
    }
    Ok(out)
}

/// Build one chain-family Python metadata dict: the family's newest exchange
/// stamp and the pool membership. It carries no maps, because the door that
/// produced it read none.
fn build_chain_snapshot_py<'py>(
    py: Python<'py>,
    snapshot: &PoolChainSnapshot,
) -> PyResult<Bound<'py, PyDict>> {
    let out = PyDict::new(py);
    match snapshot.newest_block() {
        Some(block) => out.set_item("newest_block", block)?,
        None => out.set_item("newest_block", py.None())?,
    }
    let pools = PySet::empty(py)?;
    for key in snapshot.pools() {
        pools.add(pool_id_py(py, key).into_any())?;
    }
    out.set_item("pools", pools)?;
    Ok(out)
}

/// Build one chain-family Python liquidity dict: the batch maps keyed by the
/// family's pool identity (V3 by address string, V4 by `(address, pool_hash)`
/// tuple), with the chain they were read for.
fn build_chain_liquidity_snapshot_py<'py>(
    py: Python<'py>,
    snapshot: &PoolChainLiquiditySnapshot,
) -> PyResult<Bound<'py, PyDict>> {
    let out = PyDict::new(py);
    out.set_item("chain_id", snapshot.chain_id())?;
    let maps = PyDict::new(py);
    for (key, ticks) in snapshot.liquidity_maps() {
        maps.set_item(pool_key_py(py, key)?, tick_map_py(py, ticks)?)?;
    }
    out.set_item("liquidity_maps", maps)?;
    Ok(out)
}

/// One pool identity as the batch map's Python key: a checksummed address for a
/// V3 pool, a `(checksummed manager, stored pool hash)` tuple for a V4 pool.
fn pool_key_py<'py>(py: Python<'py>, key: &PoolKey) -> PyResult<Bound<'py, PyAny>> {
    match key {
        PoolKey::V3(address) => Ok(PyString::new(py, &address.to_checksum(None)).into_any()),
        PoolKey::V4 {
            pool_manager,
            pool_hash,
        } => Ok(PyTuple::new(
            py,
            [
                PyString::new(py, &pool_manager.to_checksum(None)).into_any(),
                PyString::new(py, pool_hash).into_any(),
            ],
        )?
        .into_any()),
    }
}

/// One pool identity as the membership set's Python member: the checksummed V3
/// pool address, or the V4 stored pool hash (the raw `get_pools` spelling).
fn pool_id_py<'py>(py: Python<'py>, key: &PoolKey) -> Bound<'py, PyString> {
    match key {
        PoolKey::V3(address) => PyString::new(py, &address.to_checksum(None)),
        PoolKey::V4 { pool_hash, .. } => PyString::new(py, pool_hash),
    }
}

/// One pool's batch tick map as `{tick: (gross, net)}`.
fn tick_map_py<'py>(py: Python<'py>, ticks: &TickMap) -> PyResult<Bound<'py, PyDict>> {
    let out = PyDict::new(py);
    for (tick, (gross, net)) in ticks {
        let pair = PyTuple::new(
            py,
            [u256_to_py(py, gross)?, net.into_pyobject(py)?.into_any()],
        )?;
        out.set_item(tick, pair)?;
    }
    Ok(out)
}
