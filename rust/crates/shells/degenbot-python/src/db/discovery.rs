//! `PyO3` seam for the pool discovery row inputs.
//!
//! The row inputs ([`PyV2PoolRowInput`] / [`PyV3PoolRowInput`] /
//! [`PyV4PoolRowInput`]) are the Python constructor surface over the core's
//! `*PoolRowInput` structs; the pool-updater shells build them and hand them to
//! [`crate::db::pool_chunk`], whose doors write rows and the exchange cursor as
//! one atomic backfill chunk. Exchange and pool-manager configuration lives in
//! [`crate::db::exchange_config`], whose capability owns those rows.

use pyo3::prelude::*;

use crate::address_utils::parse_address;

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
