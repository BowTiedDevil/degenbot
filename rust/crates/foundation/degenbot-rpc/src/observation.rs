//! The production chain-observation adapter: the RPC core's own head and
//! exact-height reads, reported raw so `degenbot-db` mints the evidence.
//!
//! [`ObservationProvider`] is the seam a read door takes (ADR-112 D3), and this
//! is the adapter a host injects into it. It belongs here rather than in a
//! protocol crate because observing a chain is not a protocol: every read family
//! — Aave markets, pool chains — judges its evidence against the same head pair,
//! so the one implementation serves them all. The `degenbot-db` edge is this
//! crate's only persistence dependency and exists solely to implement the seam;
//! no database handle is held or taken, so a caller's observation and finalized
//! read always resolve outside a `SQLite` transaction.
//!
//! Nothing here re-resolves a target or invents a reorg ceiling. The head pair is
//! [`observe_head`], and the canonical hash is
//! [`AlloyProvider::get_block_hash_at`]'s exact-height read. A fact the endpoint
//! cannot state stays absent — a height with no block reports no hash, and an
//! endpoint that answers no finalized block reports no watermark — so the typed
//! `MissingCanonicalHash`/`MissingFinalized` refusals remain `degenbot-db`'s.
//! Only a read that FAILS is a [`ObservationError::Provider`].

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use alloy::network::Ethereum;
use alloy::primitives::B256;
use alloy::providers::Provider;
use degenbot_db::read_session::{
    CursorPeek, FinalityFacts, ObservationError, ObservationFacts, ObservationProvider,
};

use crate::block_target::observe_head;
use crate::provider::AlloyProvider;

/// The production observation provider: the injected endpoint handle, and the
/// two facts reads a finalized proof is judged against.
///
/// Cloning shares the endpoint (the handle is itself an `Arc`), so a host can
/// hand one adapter to every read door it owns.
#[derive(Clone)]
pub struct AlloyObservationProvider {
    provider: AlloyProvider,
}

impl AlloyObservationProvider {
    /// The adapter over `provider`, an already-built endpoint handle.
    #[must_use]
    pub fn new(provider: AlloyProvider) -> Self {
        Self { provider }
    }
}

/// The facts future one provider call resolves to: boxed, because the two reads
/// compose different `async` bodies while the seam names one future per call.
type FactFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ObservationError>> + 'a>>;

impl ObservationProvider for AlloyObservationProvider {
    type Observe<'a>
        = FactFuture<'a, ObservationFacts>
    where
        Self: 'a;

    type Finalize<'a>
        = FactFuture<'a, FinalityFacts>
    where
        Self: 'a;

    fn observe(&self) -> Self::Observe<'_> {
        Box::pin(head_facts(self.provider.provider_arc()))
    }

    fn finalize(&self, peek: CursorPeek) -> Self::Finalize<'_> {
        Box::pin(finalized_facts(&self.provider, peek))
    }
}

/// The head facts one observation reports: the chain's latest/finalized pair,
/// stamped with the wall clock the pair was acquired at.
///
/// The watermark is reported exactly as the endpoint answered it: a null
/// `finalized` read leaves it `None`, and `FinalityEvidence`'s own
/// `MissingFinalized` refusal decides what a proof may do without one.
async fn head_facts(
    provider: Arc<dyn Provider<Ethereum>>,
) -> Result<ObservationFacts, ObservationError> {
    let head = observe_head(&provider)
        .await
        .map_err(|error| ObservationError::Provider {
            fault: error.to_string(),
        })?;
    Ok(ObservationFacts {
        observed_at_ms: observed_at_ms(),
        chain_head: i64::try_from(head.latest).map_err(|_| ObservationError::InvalidFact {
            field: "chain_head",
            value: head.latest.to_string(),
        })?,
        finalized: head.finalized,
    })
}

/// The finalized cursor facts: the canonical hash at exactly `peek.height()`,
/// paired with a fresh observation of the head it was taken beside.
async fn finalized_facts(
    provider: &AlloyProvider,
    peek: CursorPeek,
) -> Result<FinalityFacts, ObservationError> {
    let canonical_cursor_hash: Option<B256> = provider
        .get_block_hash_at(peek.height())
        .await
        .map_err(|error| ObservationError::Provider {
            fault: error.to_string(),
        })?;
    Ok(FinalityFacts {
        observation: head_facts(provider.provider_arc()).await?,
        cursor_height: peek.height(),
        canonical_cursor_hash,
    })
}

/// The wall clock this observation was taken at, in epoch milliseconds — the
/// clock every evidence-stamping caller reads, so a test can place its own
/// judgment at the same instant.
///
/// A clock that cannot name an instant reports `-1`, which the facts' own
/// validation refuses as `InvalidFact`: the refusal stays in one place.
#[must_use]
pub fn observed_at_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(-1)
}
