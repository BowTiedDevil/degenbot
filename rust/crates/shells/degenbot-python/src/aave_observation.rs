//! The Aave observation adapter a read door injects.
//!
//! The adapter itself is `degenbot-aave`'s production
//! [`degenbot_aave::AlloyObservationProvider`], so only a build carrying
//! `aave-updater` has one to hand over. The result type is deliberately
//! feature-independent: a build without the domain answers the same question
//! with [`AaveObservationAdapter::ObservationUnavailable`] instead of failing to
//! compile, and `just test-rust-binding-no-default` executes that arm rather than
//! trusting the no-default build's silence.
//!
//! No database door is involved: the caller builds the adapter first and only
//! then enters a read session, so no RPC can run inside a `SQLite` transaction.

use degenbot_core::errors::ProviderError;

/// The observation adapter a read session injects, or the typed absence of one.
#[derive(Clone)]
pub enum AaveObservationAdapter {
    /// The production adapter over the endpoint this call built.
    #[cfg(feature = "aave-updater")]
    Available(degenbot_aave::AlloyObservationProvider),
    /// This build carries no `aave-updater`, so no adapter exists to inject.
    ObservationUnavailable,
}

/// Build the Aave observation adapter over `rpc_url`.
///
/// The transport comes from the shell's one live-provider construction path
/// ([`crate::provider_seam::live_provider`], driven through
/// [`crate::provider_seam::drive`]), so this seam acquires the adapter the same
/// way every other updater-family seam acquires its provider.
///
/// # Errors
///
/// [`ProviderError`] when the transport cannot be built.
#[cfg(feature = "aave-updater")]
pub fn aave_observation_adapter(rpc_url: &str) -> Result<AaveObservationAdapter, ProviderError> {
    let provider = crate::provider_seam::drive(crate::provider_seam::live_provider(
        rpc_url,
        crate::provider_seam::UPDATER_MAX_RETRIES,
    ))?;
    Ok(AaveObservationAdapter::Available(
        degenbot_aave::AlloyObservationProvider::new(provider),
    ))
}

/// The `aave-updater`-less build's answer: there is no adapter to inject, and
/// nothing is dialed to find that out.
///
/// The signature and the error channel match the other arm, so a caller's
/// handling does not depend on which domains its build selected.
///
/// # Errors
///
/// Never: a build with no adapter has nothing to build and nothing to fail.
#[cfg(not(feature = "aave-updater"))]
#[expect(clippy::unnecessary_wraps)]
// reason: one factory signature serves both builds, so a caller's handling does
// not depend on the domains its build selected.
pub fn aave_observation_adapter(_rpc_url: &str) -> Result<AaveObservationAdapter, ProviderError> {
    Ok(AaveObservationAdapter::ObservationUnavailable)
}

#[cfg(test)]
#[expect(clippy::expect_used)]
// reason: a factory test refuses by panicking — a build that answered the wrong
// arm is a harness defect that must stop the test.
mod tests {
    use super::*;

    /// The refusal is runtime behavior, so it executes here: the URL names no
    /// reachable endpoint, and a build with no adapter never dials it.
    #[cfg(not(feature = "aave-updater"))]
    #[test]
    fn a_build_without_the_updater_injects_no_adapter() {
        let adapter =
            aave_observation_adapter("http://127.0.0.1:1").expect("the no-adapter arm cannot fail");

        assert!(matches!(
            adapter,
            AaveObservationAdapter::ObservationUnavailable
        ));
    }

    /// The default build's arm: the adapter is present, over the endpoint the
    /// URL names (an HTTP transport is built without dialing it).
    #[cfg(feature = "aave-updater")]
    #[test]
    fn the_updater_build_injects_the_production_adapter() {
        let adapter = aave_observation_adapter("http://127.0.0.1:1")
            .expect("an HTTP transport is built without a round trip");

        assert!(matches!(adapter, AaveObservationAdapter::Available(_)));
    }
}
