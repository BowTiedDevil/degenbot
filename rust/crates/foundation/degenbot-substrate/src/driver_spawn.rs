//! The driver spawn seam: the exit vocabulary, loop-future, and spawn-factory
//! types a host hands a strategy driver.
//!
//! These are pure mechanics (a future, an exit enum, a once-only factory and
//! the lane namespace it is handed), so they live in the substrate both the
//! host and the strategy crates compose as peers — a strategy boot can mint
//! its spawn factory without depending on any host crate.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::nonce::StrategyId;

/// A lane's run-artifact namespace under the host state root.
///
/// A strategy that owns process-lifetime artifacts writes them under its own
/// name so two drivers on one host cannot collide on a shared path. The value
/// carries the lane root and its standard session and quarantine subdirectories;
/// each consumer appends its own file names under those directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneNamespace {
    root: PathBuf,
}

impl LaneNamespace {
    /// The namespace `<state_root>/<id>`.
    #[must_use]
    pub fn under(state_root: impl Into<PathBuf>, id: &StrategyId) -> Self {
        Self {
            root: state_root.into().join(id.as_str()),
        }
    }

    /// The lane's root directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The lane's session directory.
    #[must_use]
    pub fn session_dir(&self) -> PathBuf {
        self.root.join("session")
    }

    /// The lane's quarantine directory.
    #[must_use]
    pub fn quarantine_dir(&self) -> PathBuf {
        self.root.join("quarantine")
    }
}

/// Why a driver's loop returned, in the host's vocabulary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverExit {
    /// The loop stopped on request; no tombstone.
    Stopped,
    /// The loop halted itself; the cause becomes the tombstone detail.
    Halted(String),
}

/// Why a stop request was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DriverStopRefusal {
    /// The loop already returned: its terminal fact is written and the latch
    /// never moves again.
    #[error("the loop already returned")]
    AlreadyEnded,
    /// This lane's loop does not drain a stop request: its own end is its only
    /// clean exit, so the request was not served. The lane declares this at its
    /// driving edge ([`StopLatch::declare`]), which is what keeps a door that
    /// cannot stop anything from answering as though it had.
    #[error("this lane's stop is its own end, not a stop request")]
    NotDrained,
    /// The lane has not declared what it does with a stop request yet: its boot
    /// is running, so neither "served" nor "not served" can be answered. The
    /// declaration lands as the lane's boot starts, so this is the driving edge's
    /// own window, never a steady state.
    #[error("the lane has not declared its stop posture yet")]
    NotYetDeclared,
    /// The latch carries a posture byte that is neither "not declared" nor a
    /// declared posture: corruption, never the transient boot window.
    #[error("the stop latch carries unknown posture code {0}")]
    CorruptPosture(u8),
}

/// What a driver's loop does with a stop request, as the lane declares it when its
/// boot runs.
///
/// The declaration is the lane's, because only the lane knows: the host mints the
/// latch and cannot see inside the loop it is booting, so an absent declaration is
/// not an arm: it is [`DriverStopRefusal::NotYetDeclared`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopPosture {
    /// The loop drains the latch on every iteration, so a request ends it early.
    Drained,
    /// The loop's own end is its only clean exit; a request is refused rather than
    /// accepted and ignored.
    SessionEndOnly,
}

impl StopPosture {
    const fn code(self) -> u8 {
        match self {
            Self::Drained => 1,
            Self::SessionEndOnly => 2,
        }
    }

    const fn from_code(code: u8) -> Result<Option<Self>, u8> {
        match code {
            0 => Ok(None),
            1 => Ok(Some(Self::Drained)),
            2 => Ok(Some(Self::SessionEndOnly)),
            other => Err(other),
        }
    }
}

/// The one stop latch: the host arms it, the driver's loop drains it.
///
/// A clone travels into the driver's boot ([`DriverStart::stop`]) and the host
/// keeps another, so the loop's own iteration and the host's stop request read
/// one fact instead of two encodings of it. The loop's terminal write closes the
/// latch, which is what makes a request after the return a typed refusal rather
/// than a resurrection of a dead lane.
///
/// The terminal state is owned by one locked phase machine inside the latch:
/// `close()` is a single one-way `Live -> Ended` transition, so a second close
/// from the driving edge after observing the loop's exit observes the same
/// terminal fact rather than writing a second one. The end the lane reports and
/// the refusal the request gives therefore read one state.
#[derive(Debug, Clone, Default)]
pub struct StopLatch {
    inner: Arc<StopState>,
}

#[derive(Debug)]
struct StopState {
    phase: Mutex<LatchPhase>,
}

impl Default for StopState {
    fn default() -> Self {
        Self {
            phase: Mutex::new(LatchPhase::Live {
                stop: false,
                posture: 0,
            }),
        }
    }
}

/// The latch's one phase machine. `posture` is `0` until the lane declares its
/// [`StopPosture`], then that posture's code: "not declared" and "declared
/// drained" are different answers, and this is the one place that difference
/// lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LatchPhase {
    Live { stop: bool, posture: u8 },
    Ended { stop: bool, posture: u8 },
}

impl StopLatch {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Arm the latch: the flag every loop iteration drains. Idempotent while the
    /// loop is live, so a stop requested before the first poll is never
    /// resurrected by the boot.
    ///
    /// # Errors
    ///
    /// [`DriverStopRefusal::AlreadyEnded`] once the loop has returned,
    /// [`DriverStopRefusal::NotYetDeclared`] while the lane's boot has not said
    /// what it does with a request, and [`DriverStopRefusal::NotDrained`] for a
    /// lane that declared [`StopPosture::SessionEndOnly`].
    pub fn request(&self) -> Result<(), DriverStopRefusal> {
        let mut state = self.inner.phase.lock();
        let LatchPhase::Live { stop, posture } = &mut *state else {
            return Err(DriverStopRefusal::AlreadyEnded);
        };
        match StopPosture::from_code(*posture) {
            Ok(None) => Err(DriverStopRefusal::NotYetDeclared),
            Ok(Some(StopPosture::SessionEndOnly)) => Err(DriverStopRefusal::NotDrained),
            Ok(Some(StopPosture::Drained)) => {
                *stop = true;
                Ok(())
            }
            Err(code) => Err(DriverStopRefusal::CorruptPosture(code)),
        }
    }

    /// Declare what this lane's loop does with a stop request. The lane's boot
    /// calls this as it starts; only the lane can say.
    ///
    /// Until it is called the latch answers
    /// [`DriverStopRefusal::NotYetDeclared`], so a door can never report a stop on
    /// no evidence that the lane would serve one — a lane that ends on its own
    /// clock declares [`StopPosture::SessionEndOnly`] and is refused instead.
    pub fn declare(&self, posture: StopPosture) {
        let mut state = self.inner.phase.lock();
        if let LatchPhase::Live { posture: slot, .. } = &mut *state {
            *slot = posture.code();
        }
    }

    /// The posture the lane declared, if its boot has declared one.
    ///
    /// # Errors
    ///
    /// The raw posture byte when it is neither `0` (not declared) nor a declared
    /// posture code: corruption is reported rather than read as "not declared".
    pub fn posture(&self) -> Result<Option<StopPosture>, u8> {
        let state = self.inner.phase.lock();
        let posture = match *state {
            LatchPhase::Live { posture, .. } | LatchPhase::Ended { posture, .. } => posture,
        };
        StopPosture::from_code(posture)
    }

    /// Whether a stop has been requested.
    #[must_use]
    pub fn requested(&self) -> bool {
        let state = self.inner.phase.lock();
        match *state {
            LatchPhase::Live { stop, .. } | LatchPhase::Ended { stop, .. } => stop,
        }
    }

    /// The loop's terminal write: the loop closes it when it returns, and the
    /// host's exiting edge closes the token it minted. Idempotent: the first
    /// close performs the one `Live -> Ended` transition, a repeat observes it.
    pub fn close(&self) {
        let _ = self.terminate();
    }

    /// The latch's one terminal transition: `Live -> Ended`. Returns whether
    /// this call performed the transition; a repeated close observes the
    /// terminal fact without writing it again.
    fn terminate(&self) -> bool {
        let mut state = self.inner.phase.lock();
        let LatchPhase::Live { stop, posture } = *state else {
            return false;
        };
        *state = LatchPhase::Ended { stop, posture };
        true
    }

    /// Whether the loop that owns this latch has returned.
    #[must_use]
    pub fn ended(&self) -> bool {
        matches!(*self.inner.phase.lock(), LatchPhase::Ended { .. })
    }
}

/// What a host hands a driver's boot at the driving edge.
///
/// One argument carries both host-minted facts: the lane's artifact namespace
/// (`None` when no state root is installed) and the latch the host arms to stop
/// this loop.
#[derive(Debug)]
pub struct DriverStart {
    /// The lane's run-artifact namespace, when a state root is installed.
    pub lane: Option<LaneNamespace>,
    /// The stop latch this loop drains and the host arms. The lane's boot declares
    /// its [`StopPosture`] on it as it starts, so a lane whose own end is its only
    /// clean exit is refused rather than armed.
    pub stop: StopLatch,
}

/// A driver's loop future, minted by its spawn factory.
///
/// Not required to be `Send`: a lane whose replay stack is single-threaded (the
/// backrun lane's `Rc`-backed buffers) is polled inline on one blocking thread
/// using the ambient multi-thread runtime by the host's `start_driving`,
/// while the factory itself must be `Send` so it can travel to that thread.
/// The ambient multi-thread runtime is what the evm2 sync DB bridge
/// (`BlockingAsyncDb::new`) requires; a dedicated current-thread runtime captures
/// no handle and forbids block-in-place, failing every `Evm2BlockSimHandle::build`.
pub type DriverFuture = Pin<Box<dyn Future<Output = DriverExit> + 'static>>;

/// The once-only factory that boots a driver's loop.
///
/// The host hands the factory a [`DriverStart`] for the driver it is starting,
/// so a lane that writes run-artifacts under its own name learns its scope at
/// the driving edge, a lane that keeps the process-global root is told so
/// explicitly, and every lane receives the stop latch its loop drains.
pub type DriverSpawnFactory = Box<dyn FnOnce(DriverStart) -> DriverFuture + Send>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_undeclared_latch_is_not_yet_declared() {
        let latch = StopLatch::new();
        assert_eq!(latch.posture(), Ok(None));
        assert_eq!(latch.request(), Err(DriverStopRefusal::NotYetDeclared));
    }

    #[test]
    fn a_corrupt_posture_byte_is_reported_not_read_as_undeclared() {
        let latch = StopLatch::new();
        *latch.inner.phase.lock() = LatchPhase::Live {
            stop: false,
            posture: 9,
        };
        assert_eq!(latch.posture(), Err(9));
        assert_eq!(
            latch.request(),
            Err(DriverStopRefusal::CorruptPosture(9)),
            "a corrupt byte must not silently present as the boot window"
        );
    }

    #[test]
    fn close_is_one_one_way_terminal_transition_not_a_duplicate_write() {
        let latch = StopLatch::new();
        latch.declare(StopPosture::Drained);
        assert_eq!(latch.request(), Ok(()));
        assert!(
            latch.terminate(),
            "the first transition writes the terminal state"
        );
        assert!(
            !latch.terminate(),
            "a repeated transition from the driving edge observes the same terminal fact"
        );
        latch.close();
        assert!(
            latch.ended(),
            "the public close reaches the same terminal state"
        );
        assert!(latch.ended());
        assert_eq!(latch.request(), Err(DriverStopRefusal::AlreadyEnded));
        assert_eq!(latch.posture(), Ok(Some(StopPosture::Drained)));
    }
}
