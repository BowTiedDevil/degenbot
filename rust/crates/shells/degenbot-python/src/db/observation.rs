//! The one chain-observation acquisition every observation-backed database
//! reader performs before it opens `SQLite`.
//!
//! The adapter is the shell's production [`ChainObservationAdapter`]
//! ([`crate::chain_observation`]) over the endpoint the caller resolved: one
//! adapter serves every read family — the Aave position aggregates, the pool
//! chain aggregates, and the chain-wide row lookups — because it observes the
//! chain, not a protocol.
//!
//! Acquisition happens here, before any reader opens its database, so no RPC can
//! run inside a `SQLite` transaction; the reader keeps the one observation and
//! every later read reuses it. A build carrying no `rpc` refuses loudly and
//! dials nothing: a fabricated chain head is never a fallback.

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

use degenbot_db::read_session::Observation;

/// Acquire the one observation a database reader is read against, from the
/// shell's production observation adapter over `rpc_url`.
///
/// # Errors
///
/// `ValueError` carrying the adapter's or the observation's own message.
#[cfg(feature = "rpc")]
pub(crate) fn acquire_observation(py: Python<'_>, rpc_url: &str) -> PyResult<Observation> {
    match crate::chain_observation::chain_observation_adapter(rpc_url)
        .map_err(|error| PyValueError::new_err(error.to_string()))?
    {
        crate::chain_observation::ChainObservationAdapter::Available(provider) => py
            .detach(|| crate::provider_seam::drive(Observation::acquire(&provider)))
            .map_err(|error| PyValueError::new_err(error.to_string())),
    }
}

/// The `rpc`-less build's answer: there is no adapter to inject, and nothing is
/// dialed to find that out.
///
/// # Errors
///
/// Always `ValueError`: this build holds no chain observation at all.
#[cfg(not(feature = "rpc"))]
pub(crate) fn acquire_observation(_py: Python<'_>, _rpc_url: &str) -> PyResult<Observation> {
    Err(PyValueError::new_err(
        "this database read requires a chain observation, and this build carries no \
         observation provider (the `rpc` feature is off)",
    ))
}
