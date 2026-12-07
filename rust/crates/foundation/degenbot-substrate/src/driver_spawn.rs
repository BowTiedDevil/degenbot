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
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;

use crate::nonce::StrategyId;

/// A lane's run-artifact namespace under the host state root.
///
/// A strategy that owns process-lifetime artifacts writes them under its own
/// name so two drivers on one host cannot collide on a shared path. The value
/// carries only the root; each consumer appends its own file names, so the
/// host stays free of the submission crate's file vocabulary.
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

    const fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Drained),
            2 => Some(Self::SessionEndOnly),
            _ => None,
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
/// The closed flag is a PUBLISHED CONSEQUENCE of that terminal write, never a
/// second source of truth: a lane that records its own end sets both in one call
/// (see the backrun loop's `LoopShared::finish`), so the end it reports and the
/// refusal it gives can never disagree; and the driving edge repeats the write
/// only after it has observed the loop's exit, which cannot invent a
/// disagreement either. Where the lane's own record is available, it is the
/// authority; the flag is the fast path a stopping caller reads.
#[derive(Debug, Clone, Default)]
pub struct StopLatch {
    inner: Arc<StopLatchState>,
}

#[derive(Debug, Default)]
struct StopLatchState {
    stop: AtomicBool,
    ended: AtomicBool,
    /// `0` until the lane declares its [`StopPosture`], then that posture's code:
    /// "not declared" and "declared drained" are different answers, and this is
    /// the one place that difference lives.
    posture: AtomicU8,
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
        if self.inner.ended.load(Ordering::Acquire) {
            return Err(DriverStopRefusal::AlreadyEnded);
        }
        match self.posture() {
            None => Err(DriverStopRefusal::NotYetDeclared),
            Some(StopPosture::SessionEndOnly) => Err(DriverStopRefusal::NotDrained),
            Some(StopPosture::Drained) => {
                self.inner.stop.store(true, Ordering::Release);
                Ok(())
            }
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
        self.inner.posture.store(posture.code(), Ordering::Release);
    }

    /// The posture the lane declared, if its boot has declared one.
    #[must_use]
    pub fn posture(&self) -> Option<StopPosture> {
        StopPosture::from_code(self.inner.posture.load(Ordering::Acquire))
    }

    /// Whether a stop has been requested.
    #[must_use]
    pub fn requested(&self) -> bool {
        self.inner.stop.load(Ordering::Acquire)
    }

    /// The loop's terminal write: the loop closes it when it returns, and the
    /// host's exiting edge closes the token it minted. Idempotent.
    pub fn close(&self) {
        self.inner.ended.store(true, Ordering::Release);
    }

    /// Whether the loop that owns this latch has returned.
    #[must_use]
    pub fn ended(&self) -> bool {
        self.inner.ended.load(Ordering::Acquire)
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
