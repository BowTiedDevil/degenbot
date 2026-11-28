//! The two-phase finalized proof: a coherent cursor peek, a provider's
//! finalized read, and one proof transaction that requires both.
//!
//! Phase one is [`ReadSession::cursor_peek`](crate::read_session::ReadSession::cursor_peek)
//! inside an `Observe` read, phase two is [`FinalityEvidence::acquire`] against
//! the injected provider, and [`DegenbotDb::require_finalized`] is the proof
//! transaction. Acquisition happens outside every transaction, so no provider
//! call can run inside `SQLite`; the proof re-reads the scope's status first and
//! refuses more than thirty seconds of evidence age, exactly as `RequireCurrent`
//! does.
//!
//! The proof does *not* require a following lifecycle, derived `Live` health, or
//! a held writer fence: a stopped record whose committed cursor is at or below
//! the actual finalized watermark still certifies settled state. What it does
//! require is that the market's committed cursor — the position the committed
//! state reaches — has not moved, that the run registry's mirror names the same
//! height, exact nonzero hash, and origin, that the hash is the provider's
//! canonical hash at that height, that the origin claims an exact position, and
//! that the height sits at or below the watermark.

use std::marker::PhantomData;

use alloy::primitives::B256;

use crate::connection::DegenbotDb;
use crate::read_session::error::{CursorHashConflict, ReadError, Refusal};
use crate::read_session::peek::CursorPeek;
use crate::read_session::provider::{ObservationError, ObservationProvider};
use crate::read_session::status::ScopeStatus;
use crate::read_session::terminal::read_terminal_cursor;
use crate::read_session::{
    read_status, refuse_stale_evidence, Admission, Observation, ReadSession, RequireFinalized,
};
use crate::sync::identity::{ProjectionFamily, ProjectionId};
use crate::sync::lifecycle::CursorOrigin;
use crate::sync::registry::RunRegistry;

/// The type-level witness that a scope's state was proven finalized.
///
/// Uninhabited and privately constructed: there is no value to forge and no
/// public constructor, so the only way to hold the witness is to be admitted by
/// [`DegenbotDb::require_finalized`]. It is a marker, not a receipt: a caller
/// names it as a type parameter (`Audit<FinalizedAt>`) and the proof's facts
/// travel with the admitted session.
pub enum FinalizedAt {}

/// The provider's finalized read of one peeked cursor, bound to the peek it
/// certifies and to a fresh observation carrying the actual watermark.
///
/// Private fields and no public constructor: [`Self::acquire`] is the only
/// mint. It binds the peeked height and origin, the observation the finalized
/// read was taken with, the actual finalized watermark, and the canonical block
/// hash the provider reported at that height.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FinalityEvidence {
    peek: CursorPeek,
    observation: Observation,
    watermark: u64,
    canonical_cursor_hash: B256,
}

impl FinalityEvidence {
    /// Acquire the proof's finality facts from `provider` against `peek`.
    ///
    /// The returned future is the provider's call, so this must be driven
    /// before the proof transaction opens; nothing inside a read session can
    /// reach it.
    ///
    /// # Errors
    ///
    /// [`ObservationError::Provider`] when the provider cannot answer,
    /// [`ObservationError::CursorHeightMismatch`] when it resolved a height
    /// other than the peeked one, [`ObservationError::MissingFinalized`] and
    /// [`ObservationError::MissingCanonicalHash`] when its finalized read lacks
    /// the facts a proof needs, and [`ObservationError::InvalidFact`] when the
    /// accompanying observation is not a chain fact.
    pub async fn acquire<P: ObservationProvider>(
        provider: &P,
        peek: CursorPeek,
    ) -> Result<Self, ObservationError> {
        let facts = provider.finalize(peek).await?;
        if facts.cursor_height != peek.height() {
            return Err(ObservationError::CursorHeightMismatch {
                peeked: peek.height(),
                reported: facts.cursor_height,
            });
        }
        let Some(canonical_cursor_hash) = facts.canonical_cursor_hash else {
            return Err(ObservationError::MissingCanonicalHash);
        };
        let Some(watermark) = facts.observation.finalized else {
            return Err(ObservationError::MissingFinalized);
        };
        Ok(Self {
            peek,
            observation: facts.observation.mint()?,
            watermark,
            canonical_cursor_hash,
        })
    }

    /// The peek this evidence certifies.
    #[must_use]
    pub const fn peek(self) -> CursorPeek {
        self.peek
    }

    /// The fresh observation the finalized read was taken with.
    #[must_use]
    pub const fn observation(self) -> Observation {
        self.observation
    }

    /// The actual finalized watermark the provider reported.
    #[must_use]
    pub const fn watermark(self) -> u64 {
        self.watermark
    }

    /// The canonical block hash the provider reported at the peeked height.
    #[must_use]
    pub const fn canonical_cursor_hash(self) -> B256 {
        self.canonical_cursor_hash
    }
}

/// The admitted proof that one scope's stored exact cursor is finalized: the
/// status the proof transaction read, the stored cursor facts that satisfied
/// every requirement, and the witness marker that ties them to
/// [`RequireFinalized`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizedProof {
    status: ScopeStatus,
    height: u64,
    hash: B256,
    origin: CursorOrigin,
    watermark: u64,
    _witness: PhantomData<FinalizedAt>,
}

impl FinalizedProof {
    /// The scope status the proof transaction read first.
    #[must_use]
    pub fn status(&self) -> &ScopeStatus {
        &self.status
    }

    /// The market's committed height, unchanged since the peek.
    #[must_use]
    pub const fn height(&self) -> u64 {
        self.height
    }

    /// The committed height's hash, identical to the certified canonical one.
    #[must_use]
    pub const fn hash(&self) -> B256 {
        self.hash
    }

    /// The stored completeness claim: `Forward` or `Continuous`.
    #[must_use]
    pub const fn origin(&self) -> CursorOrigin {
        self.origin
    }

    /// The actual finalized watermark the committed height sits at or below.
    #[must_use]
    pub const fn watermark(&self) -> u64 {
        self.watermark
    }
}

/// The completeness claim a cursor must carry to be certified: an exact
/// position with a hash. `ColdBoot` claims no position and `Unknown` claims an
/// ambiguous one, so both fail closed; a record with no claim at all is the
/// cold-boot class.
fn admit_origin(origin: Option<CursorOrigin>) -> Result<CursorOrigin, Refusal> {
    match origin {
        Some(origin @ (CursorOrigin::Forward | CursorOrigin::Continuous)) => Ok(origin),
        Some(CursorOrigin::Unknown) => Err(Refusal::Unknown),
        Some(CursorOrigin::ColdBoot) | None => Err(Refusal::ColdBoot),
    }
}

impl Admission<RequireFinalized> for FinalizedProof {
    fn admit(
        registry: &RunRegistry,
        connection: &rusqlite::Connection,
        scope: &ProjectionId,
        evidence: FinalityEvidence,
        now_ms: i64,
    ) -> Result<Self, ReadError> {
        let status = read_status(registry, connection, scope, evidence.observation(), now_ms)?;
        let status = refuse_stale_evidence::<RequireFinalized>(scope, status)?;
        let refuse = |refusal: Refusal| ReadError::Refused {
            projection: scope.clone(),
            status: Box::new(status.clone()),
            refusal,
        };

        let family = scope.family();
        let ProjectionFamily::AaveMarket(market_id) = family else {
            return Err(refuse(Refusal::UnsupportedFamily { family }));
        };
        let Some(record) = status.record() else {
            return Err(refuse(Refusal::NoStatus));
        };
        if let Err(refusal) = admit_origin(evidence.peek().origin()) {
            return Err(refuse(refusal));
        }
        if let Err(refusal) = admit_origin(record.cursor_origin) {
            return Err(refuse(refusal));
        }
        let Some(terminal) = read_terminal_cursor(connection, market_id, record)? else {
            return Err(refuse(Refusal::MissingCursor));
        };
        if terminal.height() != evidence.peek().height() {
            return Err(refuse(Refusal::CursorAdvanced {
                peeked: evidence.peek().height(),
                stored: terminal.height(),
            }));
        }
        if terminal.hash() != evidence.canonical_cursor_hash() {
            return Err(refuse(Refusal::NoncanonicalCursor {
                conflict: Box::new(CursorHashConflict {
                    stored: terminal.hash(),
                    canonical: evidence.canonical_cursor_hash(),
                }),
            }));
        }
        if terminal.height() > evidence.watermark() {
            return Err(refuse(Refusal::AboveFinalized {
                cursor_height: terminal.height(),
                watermark: evidence.watermark(),
            }));
        }
        Ok(Self {
            status,
            height: terminal.height(),
            hash: terminal.hash(),
            origin: terminal.origin(),
            watermark: evidence.watermark(),
            _witness: PhantomData,
        })
    }
}

impl ReadSession<'_, RequireFinalized> {
    /// The status the proof transaction read first, once inside its own
    /// snapshot.
    #[must_use]
    pub fn finalized_status(&self) -> &ScopeStatus {
        self.admitted.status()
    }

    /// The admitted finalized proof.
    #[must_use]
    pub fn proof(&self) -> &FinalizedProof {
        &self.admitted
    }
}

impl DegenbotDb {
    /// Run one [`RequireFinalized`] proof session over `scope`.
    ///
    /// The proof transaction reads the scope's status first and refuses
    /// evidence older than thirty seconds, then requires the market's cursor and
    /// the registry's mirror to agree on an unchanged exact height, the
    /// provider's canonical hash, an exact origin, and a height at or below the
    /// actual finalized watermark. The closure runs only for an admitted proof.
    ///
    /// # Errors
    ///
    /// [`ReadError::ObservationStale`] when the evidence is older than
    /// [`OBSERVATION_MAX_AGE_MS`](crate::read_session::OBSERVATION_MAX_AGE_MS),
    /// [`ReadError::Refused`] when the scope's stored state does not prove
    /// finalized, [`ReadError::Cursor`] when the stored cursor cannot be read as
    /// one exact position, and every [`DegenbotDb::observe`] failure.
    pub fn require_finalized<R>(
        &self,
        scope: &ProjectionId,
        evidence: FinalityEvidence,
        read: impl FnOnce(&ReadSession<'_, RequireFinalized>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError> {
        self.read_session(scope, evidence, crate::read_session::now_ms(), read)
    }

    /// [`Self::require_finalized`] against an explicit clock, so a test can
    /// place the evidence and the freshness judgment at the same instant.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::require_finalized`].
    #[cfg(test)]
    pub(crate) fn require_finalized_at<R>(
        &self,
        scope: &ProjectionId,
        evidence: FinalityEvidence,
        now_ms: i64,
        read: impl FnOnce(&ReadSession<'_, RequireFinalized>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError> {
        self.read_session(scope, evidence, now_ms, read)
    }
}
