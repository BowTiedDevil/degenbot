//! The connector-index fixture: the index built from ONE roster read through
//! the production session door, with validated observation evidence.
//!
//! The evidence is minted by a fixture `ObservationProvider` through the same
//! validation a production provider's facts go through, so a probe cannot
//! fabricate an observation.

#![expect(clippy::expect_used, clippy::panic)]

use std::future::Future;
use std::path::Path;
use std::task::{Context, Poll, Waker};

use degenbot_db::connection::DegenbotDb;
use degenbot_db::read_session::{
    CursorPeek, FinalityFacts, Observation, ObservationError, ObservationFacts,
    ObservationProvider, PoolChainScope,
};
use degenbot_substrate::connector_index::V2ConnectorIndex;

struct FixtureHead;

impl ObservationProvider for FixtureHead {
    type Observe<'a> = std::future::Ready<Result<ObservationFacts, ObservationError>>;
    type Finalize<'a> = std::future::Ready<Result<FinalityFacts, ObservationError>>;

    fn observe(&self) -> Self::Observe<'_> {
        std::future::ready(Ok(ObservationFacts {
            observed_at_ms: 0,
            chain_head: 21_000_000,
            finalized: None,
        }))
    }

    fn finalize(&self, _peek: CursorPeek) -> Self::Finalize<'_> {
        std::future::ready(Err(ObservationError::Provider {
            fault: "this fixture reads no finalized cursor".into(),
        }))
    }
}

fn observation() -> Observation {
    let mut future = std::pin::pin!(Observation::acquire(&FixtureHead));
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(Ok(observation)) => observation,
        Poll::Ready(Err(error)) => panic!("the fixture head mints no evidence: {error}"),
        Poll::Pending => panic!("a ready-provider observation resolves on its first poll"),
    }
}

/// The connector index for `chain_id`, built from one roster cut over
/// `db_path` — the same door the strategy boot opens.
#[expect(
    clippy::redundant_closure_for_method_calls,
    reason = "the method path cannot satisfy the door's late-bound session lifetime, so the \
              closure states the call instead"
)]
pub(crate) fn connector_index(db: &DegenbotDb, db_path: &Path, chain_id: i64) -> V2ConnectorIndex {
    let scope = PoolChainScope::chain(db_path, chain_id).expect("the chain scope");
    let roster = db
        .observe_pool_chain(&scope, observation(), |session| session.connector_roster())
        .expect("the connector roster reads");
    V2ConnectorIndex::from_connector_roster(&roster)
}
