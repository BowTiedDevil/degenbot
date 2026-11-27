//! The decision-shaped scope status one read transaction sees.

use crate::read_session::error::{Refusal, StaleCause};
use crate::sync::fence::FenceProbe;
use crate::sync::identity::ProjectionId;
use crate::sync::lifecycle::{require_current_admits, Health, Lifecycle};
use crate::sync::registry::RunRecord;

/// One scope's coherent status: the current run record, the fence probe taken
/// beside it, the derived health, and the ages the judgment rests on.
///
/// The registry row comes from this transaction's snapshot and the fence probe
/// is a live file lock taken once for this status, so the pair is internally
/// coherent. It is a snapshot of a judgment, not an invariant: a later status
/// in the same session still sees the same row but may see a different fence
/// state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeStatus {
    projection: ProjectionId,
    record: Option<RunRecord>,
    fence: FenceProbe,
    health: Health,
    heartbeat_age_ms: Option<i64>,
    observation_age_ms: i64,
}

impl ScopeStatus {
    pub(crate) fn new(
        projection: ProjectionId,
        record: Option<RunRecord>,
        fence: FenceProbe,
        health: Health,
        heartbeat_age_ms: Option<i64>,
        observation_age_ms: i64,
    ) -> Self {
        Self {
            projection,
            record,
            fence,
            health,
            heartbeat_age_ms,
            observation_age_ms,
        }
    }

    /// The scope this status describes.
    #[must_use]
    pub fn projection(&self) -> &ProjectionId {
        &self.projection
    }

    /// The current run record, when the scope has one.
    #[must_use]
    pub fn record(&self) -> Option<&RunRecord> {
        self.record.as_ref()
    }

    /// What the fence probe saw under this status.
    #[must_use]
    pub fn fence(&self) -> FenceProbe {
        self.fence
    }

    /// The health derived from the record and the probe.
    #[must_use]
    pub fn health(&self) -> Health {
        self.health
    }

    /// The record's lifecycle, when it has one.
    #[must_use]
    pub fn lifecycle(&self) -> Option<Lifecycle> {
        self.record.as_ref().map(|record| record.lifecycle)
    }

    /// How old the run's recorded heartbeat is, when it has one.
    #[must_use]
    pub fn heartbeat_age_ms(&self) -> Option<i64> {
        self.heartbeat_age_ms
    }

    /// How old the evidence this status was judged against is.
    #[must_use]
    pub fn observation_age_ms(&self) -> i64 {
        self.observation_age_ms
    }

    /// Why this status cannot carry a current read, or `None` when it can.
    ///
    /// Crate-private: only a fresh-evidence `RequireCurrent` admission may
    /// turn this judgment into a read, so no door can be reached from an
    /// `Observe` session.
    pub(crate) fn refusal(&self) -> Option<Refusal> {
        let Some(record) = self.record.as_ref() else {
            return Some(Refusal::NoStatus);
        };
        if require_current_admits(record.lifecycle, self.health) {
            return None;
        }
        if record.lifecycle != Lifecycle::Following {
            return Some(Refusal::NotFollowing {
                lifecycle: record.lifecycle,
            });
        }
        Some(match self.health {
            Health::Stale => Refusal::Stale {
                cause: self.stale_cause(),
            },
            Health::Compromised => Refusal::Compromised {
                fault: self.compromised_fault(),
            },
            other => Refusal::NotLive { health: other },
        })
    }

    fn stale_cause(&self) -> StaleCause {
        match self.fence {
            FenceProbe::Free(_) => StaleCause::FenceFree,
            FenceProbe::Held(_) | FenceProbe::Missing => match self.heartbeat_age_ms {
                Some(heartbeat_age_ms) => StaleCause::HeartbeatOld { heartbeat_age_ms },
                None => StaleCause::NoHeartbeat,
            },
        }
    }

    fn compromised_fault(&self) -> String {
        match self.fence {
            FenceProbe::Missing => {
                "no fence file exists while the record says a run is active".to_string()
            }
            FenceProbe::Free(_) | FenceProbe::Held(_) => {
                "the fence identity is not the one the record captured".to_string()
            }
        }
    }
}
