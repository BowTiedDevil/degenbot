//! The sealed read policies: what a session enforces before it runs a read.

mod sealed {
    pub trait Sealed {}
}

/// What a read session admits before it hands any row to its closure.
///
/// Sealed: the two markers in this module are the only implementations, so no
/// caller can mint a policy that skips admission.
pub trait Policy: sealed::Sealed {
    /// What the door hands the session once it has admitted the read: `()` for
    /// [`Observe`], the validated status for [`RequireCurrent`].
    type Admitted;

    /// The oldest evidence this policy admits, in milliseconds. `None` accepts
    /// any age and reports it on the session instead of refusing.
    const MAX_OBSERVATION_AGE_MS: Option<i64>;
}

/// Coherent data and status without an availability requirement.
///
/// The closure sees the scope's status as it is; a missing or stale run is
/// reported, never refused.
pub enum Observe {}

impl sealed::Sealed for Observe {}

impl Policy for Observe {
    type Admitted = ();
    const MAX_OBSERVATION_AGE_MS: Option<i64> = None;
}

/// A healthy, following run: `Following` lifecycle and derived `Live` health,
/// judged against evidence no older than
/// [`OBSERVATION_MAX_AGE_MS`](crate::read_session::OBSERVATION_MAX_AGE_MS).
pub enum RequireCurrent {}

impl sealed::Sealed for RequireCurrent {}

impl Policy for RequireCurrent {
    type Admitted = crate::read_session::ScopeStatus;
    const MAX_OBSERVATION_AGE_MS: Option<i64> = Some(crate::read_session::OBSERVATION_MAX_AGE_MS);
}
