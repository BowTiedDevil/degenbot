//! The sealed read policies: what a session enforces before it runs a read.

use crate::read_session::Observation;

mod sealed {
    pub trait Sealed {}
}

/// What a read session admits before it hands any row to its closure.
///
/// Sealed: the three markers in this module are the only implementations, so
/// no caller can mint a policy that skips admission.
pub trait Policy: sealed::Sealed {
    /// What the door hands the session once it has admitted the read: `()` for
    /// [`Observe`], the validated status for [`RequireCurrent`], and the
    /// finalized proof for [`RequireFinalized`].
    type Admitted;

    /// The evidence this policy is judged against: an [`Observation`] for the
    /// policies that judge chain freshness alone, and the two-phase
    /// [`FinalityEvidence`] for [`RequireFinalized`], whose proof also binds a
    /// coherent cursor peek and the provider's certified hash.
    type Evidence: Copy;

    /// The oldest evidence this policy admits, in milliseconds. `None` accepts
    /// any age and reports it on the session instead of refusing.
    const MAX_OBSERVATION_AGE_MS: Option<i64>;

    /// The chain observation this evidence carries, which the session exposes
    /// and the staleness judgment measures.
    #[doc(hidden)]
    fn observation(evidence: Self::Evidence) -> Observation;
}

/// Coherent data and status without an availability requirement.
///
/// The closure sees the scope's status as it is; a missing or stale run is
/// reported, never refused.
pub enum Observe {}

impl sealed::Sealed for Observe {}

impl Policy for Observe {
    type Admitted = ();
    type Evidence = Observation;
    const MAX_OBSERVATION_AGE_MS: Option<i64> = None;

    fn observation(evidence: Observation) -> Observation {
        evidence
    }
}

/// A healthy, following run: `Following` lifecycle and derived `Live` health,
/// judged against evidence no older than
/// [`OBSERVATION_MAX_AGE_MS`](crate::read_session::OBSERVATION_MAX_AGE_MS).
pub enum RequireCurrent {}

impl sealed::Sealed for RequireCurrent {}

impl Policy for RequireCurrent {
    type Admitted = crate::read_session::ScopeStatus;
    type Evidence = Observation;
    const MAX_OBSERVATION_AGE_MS: Option<i64> = Some(crate::read_session::OBSERVATION_MAX_AGE_MS);

    fn observation(evidence: Observation) -> Observation {
        evidence
    }
}

/// State at or below the actual finalized watermark: the two-phase proof that a
/// scope's committed exact cursor is settled.
///
/// The proof reads the scope's status first, refuses evidence older than
/// [`OBSERVATION_MAX_AGE_MS`](crate::read_session::OBSERVATION_MAX_AGE_MS), and
/// then requires an unchanged cursor height since the peek, a stored exact hash
/// identical to the provider's canonical one, an exact origin, and a height at
/// or below the watermark. It requires no following lifecycle, no derived
/// `Live` health, and no held writer fence: a stopped record with a finalized
/// cursor still proves settled state.
pub enum RequireFinalized {}

impl sealed::Sealed for RequireFinalized {}

impl Policy for RequireFinalized {
    type Admitted = crate::read_session::FinalizedProof;
    type Evidence = crate::read_session::FinalityEvidence;
    const MAX_OBSERVATION_AGE_MS: Option<i64> = Some(crate::read_session::OBSERVATION_MAX_AGE_MS);

    fn observation(evidence: Self::Evidence) -> Observation {
        evidence.observation()
    }
}
