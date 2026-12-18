//! The chain-observation adapter a read door injects.
//!
//! The adapter itself is `degenbot-rpc`'s production
//! [`degenbot_rpc::observation::AlloyObservationProvider`], so a build carrying
//! `rpc` has one to hand over and a build without it has none. The result type is
//! deliberately feature-independent: a build without `rpc` answers the same
//! question with [`ChainObservationAdapter::Unavailable`] instead of failing to
//! compile, and `just test-rust-binding-no-default` executes that arm rather than
//! trusting the no-rpc build's silence.
//!
//! One adapter serves every read family — the Aave position aggregates and the
//! pool chain aggregates alike — because it observes the chain, not a protocol.
//!
//! No database door is involved: the caller builds the adapter first and only
//! then enters a read session, so no RPC can run inside a `SQLite` transaction.

use degenbot_core::errors::ProviderError;
#[cfg(feature = "db")]
use degenbot_db::read_session::Observation;
#[cfg(feature = "db")]
use pyo3::exceptions::PyValueError;
#[cfg(feature = "db")]
use pyo3::prelude::*;

/// The observation adapter a read session injects, or the typed absence of one.
#[derive(Clone)]
pub enum ChainObservationAdapter {
    /// The production adapter over the endpoint this call built.
    #[cfg(feature = "rpc")]
    Available(degenbot_rpc::observation::AlloyObservationProvider),
    /// This build carries no `rpc`, so no adapter exists to inject.
    #[cfg(not(feature = "rpc"))]
    Unavailable,
}

/// Build the chain-observation adapter over `rpc_url`.
///
/// The transport comes from the shell's one live-provider construction path
/// ([`crate::provider_seam::live_provider`], driven through
/// [`crate::provider_seam::drive`]), so this seam acquires the adapter the same
/// way every other updater-family seam acquires its provider.
///
/// # Errors
///
/// [`ProviderError`] when the transport cannot be built.
#[cfg(feature = "rpc")]
pub fn chain_observation_adapter(rpc_url: &str) -> Result<ChainObservationAdapter, ProviderError> {
    let provider = crate::provider_seam::drive(crate::provider_seam::live_provider(
        rpc_url,
        crate::provider_seam::UPDATER_MAX_RETRIES,
    ))?;
    Ok(ChainObservationAdapter::Available(
        degenbot_rpc::observation::AlloyObservationProvider::new(provider),
    ))
}

/// The `rpc`-less build's answer: there is no adapter to inject, and nothing is
/// dialed to find that out.
///
/// The signature and the error channel match the other arm, so a caller's
/// handling does not depend on which domains its build selected.
///
/// # Errors
///
/// Never: a build with no adapter has nothing to build and nothing to fail.
#[cfg(not(feature = "rpc"))]
#[expect(clippy::unnecessary_wraps)]
// reason: one factory signature serves both builds, so a caller's handling does
// not depend on the domains its build selected.
pub fn chain_observation_adapter(_rpc_url: &str) -> Result<ChainObservationAdapter, ProviderError> {
    Ok(ChainObservationAdapter::Unavailable)
}

/// A chain observation acquired before any database handle exists, so the
/// read-session constructor that requires it cannot run an RPC inside a
/// SQLite transaction. The inner observation is reachable only through this
/// type, which the adapter factory produces.
#[cfg(feature = "db")]
pub(crate) struct AcquiredObservation(Observation);

#[cfg(feature = "db")]
impl AcquiredObservation {
    /// The observation the read session runs against.
    pub(crate) fn into_inner(self) -> Observation {
        self.0
    }

    /// The test-only door for a fixture observation.
    #[cfg(test)]
    pub(crate) const fn for_test(observation: Observation) -> Self {
        Self(observation)
    }
}

/// Build the adapter over `rpc_url` and acquire its one chain observation.
///
/// # Errors
///
/// `ValueError` carrying the adapter's or the observation's own message.
#[cfg(all(feature = "db", feature = "rpc"))]
pub(crate) fn acquire_observation(py: Python<'_>, rpc_url: &str) -> PyResult<AcquiredObservation> {
    match chain_observation_adapter(rpc_url)
        .map_err(|error| PyValueError::new_err(error.to_string()))?
    {
        ChainObservationAdapter::Available(provider) => py
            .detach(|| crate::provider_seam::drive(Observation::acquire(&provider)))
            .map(AcquiredObservation)
            .map_err(|error| PyValueError::new_err(error.to_string())),
    }
}

/// The `rpc`-less build's answer: there is no observation to hand over.
///
/// # Errors
///
/// Always `ValueError`: this build holds no chain observation at all.
#[cfg(all(feature = "db", not(feature = "rpc")))]
pub(crate) fn acquire_observation(
    _py: Python<'_>,
    _rpc_url: &str,
) -> PyResult<AcquiredObservation> {
    Err(PyValueError::new_err(
        "this database read requires a chain observation, and this build carries no \
         observation provider (the `rpc` feature is off)",
    ))
}

#[cfg(test)]
#[expect(clippy::expect_used)]
// reason: a factory test refuses by panicking — a build that answered the wrong
// arm is a harness defect that must stop the test.
mod tests {
    use super::*;

    /// The refusal is runtime behavior, so it executes here: the URL names no
    /// reachable endpoint, and a build with no adapter never dials it.
    #[cfg(not(feature = "rpc"))]
    #[test]
    fn a_build_without_rpc_injects_no_adapter() {
        let adapter = chain_observation_adapter("http://127.0.0.1:1")
            .expect("the no-adapter arm cannot fail");

        assert!(matches!(adapter, ChainObservationAdapter::Unavailable));
    }

    /// The default build's arm: the adapter is present, over the endpoint the
    /// URL names (an HTTP transport is built without dialing it).
    #[cfg(feature = "rpc")]
    #[test]
    fn the_rpc_build_injects_the_production_adapter() {
        let adapter = chain_observation_adapter("http://127.0.0.1:1")
            .expect("an HTTP transport is built without a round trip");

        assert!(matches!(adapter, ChainObservationAdapter::Available(_)));
    }
}
