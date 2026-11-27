//! The caller-acquired chain evidence a read policy is judged against.

/// When a chain observation was taken, the head it saw, and the finalized
/// watermark when the caller needed one.
///
/// Acquisition is not public yet: the M1.2b observation provider mints these
/// against a live chain, so nothing outside this crate can fabricate the
/// evidence a `RequireCurrent` read is judged against. It is acquired before
/// the read transaction opens, so no RPC runs inside one; the staleness
/// judgment itself belongs to the policy's admission, inside the transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    observed_at_ms: i64,
    chain_head: i64,
    finalized: Option<i64>,
}

impl Observation {
    /// Evidence at an explicit clock, with no finalized watermark. Test-only
    /// until the observation provider can mint real evidence.
    #[cfg(test)]
    pub(crate) const fn at(observed_at_ms: i64, chain_head: i64) -> Self {
        Self {
            observed_at_ms,
            chain_head,
            finalized: None,
        }
    }

    /// Evidence carrying the finalized watermark a `RequireFinalized` read will
    /// require (M1.2b). Test-only for the same reason.
    #[cfg(test)]
    pub(crate) const fn finalized_at(observed_at_ms: i64, chain_head: i64, finalized: i64) -> Self {
        Self {
            observed_at_ms,
            chain_head,
            finalized: Some(finalized),
        }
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

    /// The finalized watermark this evidence carries, when it carries one.
    #[must_use]
    pub const fn finalized(self) -> Option<i64> {
        self.finalized
    }

    /// How old this evidence is at `now_ms`.
    #[must_use]
    pub const fn age_ms(self, now_ms: i64) -> i64 {
        now_ms.saturating_sub(self.observed_at_ms)
    }
}
