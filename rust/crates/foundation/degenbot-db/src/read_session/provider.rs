//! The injected observation door: a provider reports raw chain facts and only
//! this crate mints the evidence a read policy is judged against.
//!
//! [`ObservationProvider`] is the seam the host injects its RPC adapter into
//! (ADR-112 D3). The futures are the provider's own associated types, so this
//! crate names no runtime and gains no dependency on one: the caller drives
//! acquisition, which is why acquisition structurally happens *before* a read
//! transaction opens. No read door takes a provider, so there is no path from a
//! `SQLite` transaction back into an RPC call.
//!
//! External crates implement the trait and hand over [`ObservationFacts`] or
//! [`FinalityFacts`]; the facts are validated here and the resulting
//! [`Observation`] and [`FinalityEvidence`] have private constructors, so a
//! caller can describe the chain but cannot fabricate evidence.

use std::future::Future;

use alloy::primitives::B256;
use thiserror::Error;

use crate::read_session::peek::CursorPeek;
use crate::read_session::Observation;
use crate::sync::lifecycle::StopReason;

/// The raw facts one head observation reports: when it was taken, the head it
/// saw, and the actual finalized watermark when the endpoint answered one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservationFacts {
    /// When the provider took the observation.
    pub observed_at_ms: i64,
    /// The head the provider saw: the lag judgment's reference.
    pub chain_head: i64,
    /// The actual finalized watermark, or `None` when the endpoint answered none.
    pub finalized: Option<u64>,
}

impl ObservationFacts {
    /// The observation these facts describe, after validating them.
    ///
    /// # Errors
    ///
    /// [`ObservationError::InvalidFact`] when a fact is not a chain fact: a
    /// negative clock or head, or a finalized watermark above the observed
    /// head.
    pub(super) fn mint(self) -> Result<Observation, ObservationError> {
        if self.observed_at_ms < 0 {
            return Err(ObservationError::InvalidFact {
                field: "observed_at_ms",
                value: self.observed_at_ms.to_string(),
            });
        }
        let Ok(head) = u64::try_from(self.chain_head) else {
            return Err(ObservationError::InvalidFact {
                field: "chain_head",
                value: self.chain_head.to_string(),
            });
        };
        if self.finalized.is_some_and(|finalized| finalized > head) {
            return Err(ObservationError::InvalidFact {
                field: "finalized",
                value: format!("{:?} above the observed head {head}", self.finalized),
            });
        }
        Ok(Observation::new(
            self.observed_at_ms,
            self.chain_head,
            self.finalized,
        ))
    }
}

/// The raw facts of a finalized cursor read: the head observation that
/// accompanied it, the height the provider was asked about, and the canonical
/// block hash it found there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FinalityFacts {
    /// The head observation taken with the finalized read.
    pub observation: ObservationFacts,
    /// The height the provider resolved, which must be the peeked one.
    pub cursor_height: u64,
    /// The canonical block hash at that height, or `None` when the endpoint
    /// could not certify one.
    pub canonical_cursor_hash: Option<B256>,
}

/// Why an observation or a finalized read could not mint evidence.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ObservationError {
    /// The provider could not answer at all.
    #[error("the observation provider failed: {fault}")]
    Provider {
        /// The provider's own description of the failure.
        fault: String,
    },
    /// A reported fact is not a usable chain fact.
    #[error("the provider's {field} fact is unusable: {value}")]
    InvalidFact {
        /// The fact that could not be used.
        field: &'static str,
        /// What the provider reported.
        value: String,
    },
    /// The provider resolved a cursor height other than the peeked one, so its
    /// facts describe no position this peek can certify.
    #[error("the provider reported cursor height {reported}, but the peek read {peeked}")]
    CursorHeightMismatch {
        /// The height the coherent peek read.
        peeked: u64,
        /// The height the provider resolved.
        reported: u64,
    },
    /// The finalized read carried no watermark, so nothing finalizes the cursor.
    #[error("the provider's finalized read carries no finalized watermark")]
    MissingFinalized,
    /// The finalized read carried no canonical hash, so the peek's position
    /// cannot be hash-pinned.
    #[error("the provider's finalized read carries no canonical cursor hash")]
    MissingCanonicalHash,
}

impl ObservationError {
    /// The terminal stop reason this observation refusal records.
    ///
    /// Only a provider that could not answer at all is the exhausted
    /// observation class, because the next attempt is the provider's to serve.
    /// Every fact the seam refuses to mint — an unusable observation fact, and
    /// the finalize-only cursor-height, canonical-hash, and watermark refusals —
    /// is structural: a retry asks the same endpoint the same question and reads
    /// the same answer, so no round of the run may treat it as a retryable
    /// observation strike.
    #[must_use]
    pub const fn stop_reason(&self) -> StopReason {
        match self {
            Self::Provider { .. } => StopReason::ObservationExhausted,
            Self::InvalidFact { .. }
            | Self::CursorHeightMismatch { .. }
            | Self::MissingFinalized
            | Self::MissingCanonicalHash => StopReason::InternalFailure,
        }
    }
}

/// The injected chain-observation provider a finalized proof is judged against.
///
/// A provider reports raw facts; the required evidence types are minted here,
/// so truth stays relative to the injected provider while the ability to mint
/// stays inside `degenbot-db`.
pub trait ObservationProvider {
    /// The future the provider's head observation resolves to.
    type Observe<'a>: Future<Output = Result<ObservationFacts, ObservationError>> + 'a
    where
        Self: 'a;

    /// The future the provider's finalized cursor read resolves to.
    type Finalize<'a>: Future<Output = Result<FinalityFacts, ObservationError>> + 'a
    where
        Self: 'a;

    /// Observe the chain head and the actual finalized watermark.
    fn observe(&self) -> Self::Observe<'_>;

    /// Resolve the canonical block hash at the peeked height.
    fn finalize(&self, peek: CursorPeek) -> Self::Finalize<'_>;
}
