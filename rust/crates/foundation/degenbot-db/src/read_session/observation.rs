//! The caller-acquired chain evidence a read policy is judged against.

use crate::read_session::provider::{ObservationError, ObservationProvider};

/// When a chain observation was taken, the head it saw, and the actual
/// finalized watermark when one was needed.
///
/// There is no public constructor: [`Observation::acquire`] validates a
/// provider's raw facts and mints this evidence, so nothing outside this crate
/// can fabricate the observation a `RequireCurrent` or `RequireFinalized` read
/// is judged against. Acquisition is a provider call the caller drives, before
/// the read transaction opens; no door below calls the provider itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    observed_at_ms: i64,
    chain_head: i64,
    finalized: Option<u64>,
}

impl Observation {
    /// The evidence one injected provider observation mints.
    ///
    /// # Errors
    ///
    /// [`ObservationError::Provider`] when the provider cannot answer, and
    /// [`ObservationError::InvalidFact`] when the facts it reports are not
    /// chain facts.
    pub async fn acquire<P: ObservationProvider>(provider: &P) -> Result<Self, ObservationError> {
        provider.observe().await?.mint()
    }

    pub(super) const fn new(observed_at_ms: i64, chain_head: i64, finalized: Option<u64>) -> Self {
        Self {
            observed_at_ms,
            chain_head,
            finalized,
        }
    }

    /// Evidence at an explicit clock, with no finalized watermark.
    #[cfg(test)]
    pub(crate) const fn at(observed_at_ms: i64, chain_head: i64) -> Self {
        Self::new(observed_at_ms, chain_head, None)
    }

    /// Evidence carrying the finalized watermark a `RequireFinalized` read
    /// requires.
    #[cfg(test)]
    pub(crate) const fn finalized_at(observed_at_ms: i64, chain_head: i64, finalized: u64) -> Self {
        Self::new(observed_at_ms, chain_head, Some(finalized))
    }

    /// When the caller took this evidence.
    #[must_use]
    pub const fn observed_at_ms(self) -> i64 {
        self.observed_at_ms
    }

    /// The head the caller saw: the lag judgment's reference, never the
    /// registry's mirror.
    #[must_use]
    pub const fn chain_head(self) -> i64 {
        self.chain_head
    }

    /// The actual finalized watermark this evidence carries, when the provider
    /// reported one.
    #[must_use]
    pub const fn finalized(self) -> Option<u64> {
        self.finalized
    }

    /// How old this evidence is at `now_ms`.
    #[must_use]
    pub const fn age_ms(self, now_ms: i64) -> i64 {
        now_ms.saturating_sub(self.observed_at_ms)
    }
}
