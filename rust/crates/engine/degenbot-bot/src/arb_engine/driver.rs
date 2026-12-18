//! `EngineDriver` — the public Rust driver seam over the crate-private
//! engine (ADR-050, ADR-093 D1/D2/D5/D7).
//!
//! # Why this type exists
//!
//! The pump/solve lifecycle's only driver cannot be the `PyO3` `PyArbEngine` +
//! `PumpState` pair in `degenbot-python`:
//! [`crate::arb_engine::ArbitrageEngine`] is `pub(crate)` machinery, and the
//! public [`crate::arb_engine::EngineStages`] seam is an observer/stage surface
//! (no connect/run/close). A pure-Rust `cargo add degenbot` consumer could not
//! run the startup ritual. `EngineDriver` is the ONE driver seam above the ONE
//! engine seam.
//!
//! # Lifecycle-only (ADR-093 D1)
//!
//! The seam is the session and nothing else:
//!
//! ```text
//! claim_consumer() -> Result<EventHandoff, ClaimRefusal>   // the stream + its claim
//! connect(ws)      -> Result<Connected, ConnectRefusal>    // Detached -> Subscribed
//! run(claim)       -> Result<(), DriverError>              // Subscribed -> Running
//! close()          -> TeardownReport                       // total from every pose
//! current_phase() / is_stopped() / session_end() / wait_session_end()
//! ```
//!
//! Every engine operation is reached at [`EngineStages`] (path registry, retune,
//! inline simulator, results) or at its pose-independent core door; this type
//! does not forward them (ADR-093 D3). The Verify lifecycle is a capability of
//! its own ([`Self::verify`]), not a session move.
//!
//! # The startup ritual
//!
//! 1. [`Self::claim_consumer`] hands out the session's ordered event stream AND
//!    the [`ConsumerClaim`] that proves a consumer holds it. One hand-off per
//!    session; a second declines by name.
//! 2. [`Self::connect`] opens the WS subscriptions and observes the first
//!    complete block `W`, reporting it as [`Connected::link_block`]. It stops
//!    **before** production: no batch can flow down a stream nobody reads.
//! 3. [`Self::run`] consumes the claim, owns the `S+1..W` auto-backfill
//!    (awaiting `BlockPump::backfill_with_drain` synchronously), and spawns the
//!    live loop. Consumers never call `backfill_from_snapshot`.
//! 4. [`Self::close`] is asynchronous, total, idempotent and shared: it requests
//!    termination, waits for any in-flight move to unwind, latches the crawl's
//!    stop before joining the pump, closes the event stream exactly once, drains
//!    the walk memo after the pump is down, and publishes `StopCompleted` last.
//!
//! # The two ordering holes (ADR-093 §1.3), closed structurally
//!
//! The session's pose is private and **data-carrying** ([`crate::arb_engine::pump_session`]):
//! `Subscribed` owns the pump, `Running` owns the live loop's join fact. A move
//! the table no longer admits cannot install a payload, so a `run` landing after
//! a `close` aborts its own loop instead of arming it on a dead session, and a
//! crawl attach after teardown begins is refused by the same table.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use degenbot_core::{diag, op_error, op_info, op_warn};
use degenbot_eventhub::{HeadSender, Hub};
use degenbot_pool_updater::boot_gap::{BootClocks, BootGapPolicy, BootGapRefusal, OverrideSource};
use degenbot_substrate::session_registry::PoolIdentity;
use degenbot_substrate::state_lock::{LockSite, StateLock};
use degenbot_substrate::BotState;
use parking_lot::Mutex;
use tokio::sync::watch;

use crate::arb_engine::crawl::admission::RegistrationAdmission;
use crate::arb_engine::crawl::controller::{
    CrawlConfig, CrawlConfigError, CrawlController, CrawlHandle, CrawlHost, SnapshotArm,
};
use crate::arb_engine::crawl::flights::CrawlFlights;
use crate::arb_engine::crawl::receipt::CrawlReceipt;
use crate::arb_engine::pump_session::{
    ConnectedSession, CrawlExit, CrawlTeardown, LiveLoop, MovePayload, PumpDecline, PumpEvent,
    PumpExit, PumpPhase, PumpSession,
};
use crate::arb_engine::session_end::{
    SessionEnd, SessionEndCause, SessionEndFacts, SessionEndSlot, SessionEndWrite,
};
use crate::arb_engine::session_events::{
    ClaimRefusal, ConsumerClaim, EventHandoff, SessionEvent, SessionStream,
};
use crate::arb_engine::EngineStages;
use crate::bot_core::block_pump::{BlockPump, LivenessPhase, SubscribeState};
use crate::bot_core::reorg_coordinator::ReorgCoordinator;
use crate::bot_core::verify_lifecycle::VerifyLifecycleConfig;
use crate::bot_core::{Bot, PumpControl, RegistrationLedgerHandle, StageHandlers, VerifyLifecycle};
use crate::strategy_host::HostHub;
#[cfg(any(test, feature = "test-fixtures"))]
use degenbot_ingestion::IngestEvent as WsEvent;

/// How long [`EngineDriver::close`] waits for each loop to exit
/// **cooperatively** before escalating to `abort()`.
///
/// The pump arms a 500 ms `timed_exit_tick` whose select arm polls the shared
/// shutdown flag, so a halted session unwinds the loop normally within one
/// tick. Four ticks with margin is the window: long enough that a healthy pump
/// always returns through its own machinery, short enough that teardown stays
/// prompt. The shutdown flag is raised from outside the loop too — by this
/// teardown, and by the pump's independent liveness clock when the loop stops
/// arriving (a GIL re-entry park through `PySubscriberAdapter`, engine-lock
/// contention inside `on_drain`) — so a parked-but-reachable loop still lands
/// cooperatively. The escalation exists only for a loop that never regains
/// control at all; the [`LivenessPhase::Aborted`] phase is that landing.
pub const PUMP_STOP_GRACE: Duration = Duration::from_secs(2);

/// [`PUMP_STOP_GRACE`] in milliseconds, for the teardown log fields — the
/// `Duration::as_millis` widening kept non-truncating.
fn pump_stop_grace_ms() -> u64 {
    u64::try_from(PUMP_STOP_GRACE.as_millis()).unwrap_or(u64::MAX)
}

/// The engine's session-event ends: the ONE ordered producer and the ONE
/// consumer hand-off.
///
/// The pair is minted here rather than on the hub: `SessionEvent` is an
/// engine-owned downstream type the hub vocabulary deliberately does not name,
/// so the engine owns its stream outright. Assembly attaches the producer to
/// the stage surface and files the hand-off in the driver, so production exists
/// before any consumer can claim and the claim cannot outlive its driver.
pub struct EngineChannelHandles {
    session: tokio::sync::mpsc::UnboundedSender<SessionEvent>,
    consumer: EventHandoff,
}

impl Default for EngineChannelHandles {
    fn default() -> Self {
        Self::new()
    }
}

impl EngineChannelHandles {
    /// Mint the session's one ordered stream and its one consumer hand-off.
    #[must_use]
    pub fn new() -> Self {
        let (session, rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            session,
            consumer: EventHandoff::new(SessionStream::new(rx), ConsumerClaim::mint()),
        }
    }
}

/// A typed pump-protocol-phase violation raised at the driver boundary.
///
/// The pump-session table refuses a move with a typed
/// [`PumpDecline`](crate::arb_engine::pump_session::PumpDecline); the driver
/// wraps that in this value so a consumer matches a variant instead of parsing
/// a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseError {
    /// The rejected driver method (`"connect"`, `"run"`, `"crawl"`).
    pub method: &'static str,
    /// The pump-protocol phase at call time.
    pub current: PumpPhase,
    /// The phase boundary the method required, or `None` when the method
    /// imposes none (`close` admits every pose).
    pub required: Option<PumpPhase>,
    /// The decline's own message — the table's error text, which the Python
    /// shells surface verbatim in a `RuntimeError`.
    pub detail: String,
}

impl std::fmt::Display for PhaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for PhaseError {}

/// Why the WS transport refused a `connect` — the handshake failure with its
/// diagnostic source retained, or a session that handed back no stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubscribeRefusal {
    /// The WS handshake failed. `source` is the transport's own diagnostic, kept
    /// verbatim so the operator sees the endpoint's error and not a paraphrase.
    Handshake {
        /// The transport error text.
        source: String,
    },
    /// The session opened but handed back no WS stream.
    NoStream,
}

impl std::fmt::Display for SubscribeRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Handshake { source } => f.write_str(source),
            Self::NoStream => f.write_str("BlockPump::subscribe returned no WS stream"),
        }
    }
}

impl std::error::Error for SubscribeRefusal {}

/// Why `connect` was refused: a pose the table does not admit, or the WS
/// transport.
#[derive(Debug)]
pub enum ConnectRefusal {
    /// The session's pose does not admit `connect` (including another lifecycle
    /// move already in flight).
    Pose(PhaseError),
    /// The WS handshake failed, or handed back no stream.
    Transport(SubscribeRefusal),
}

impl std::fmt::Display for ConnectRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pose(e) => write!(f, "{e}"),
            Self::Transport(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ConnectRefusal {}

/// The `S+1..W` backfill range a failed resume left UNAPPLIED, as data.
///
/// The resume aborted with the snapshot→WS gap unclosed, so there is no live
/// loop and no pool admitted over a stale gap. The caller starts a new session;
/// a re-subscribe is refused (`Abandoned` is terminal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackfillGap {
    /// The first block that was not applied (`S + 1`).
    pub from: u64,
    /// The last block that was not applied (the WS link block `W`).
    pub to: u64,
}

impl std::fmt::Display for BackfillGap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the resume backfill failed for blocks {}-{}; the gap is UNAPPLIED and no live loop was started",
            self.from, self.to
        )
    }
}

impl std::error::Error for BackfillGap {}

/// A resume backfill failure with no identified `S+1..W` range.
///
/// The gap is not data here: cold start, `S >= W`, `W == 0`, and a stream
/// that ended mid-backfill all fail without an unapplied `S+1..W` span. The
/// failure carries the pump's detail instead of inventing an empty range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillFailure {
    /// The pump's failure detail (for example an `eth_getLogs` error).
    pub detail: String,
}

impl std::fmt::Display for BackfillFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the resume backfill failed ({}) with no unapplied gap range; no live loop was started",
            self.detail
        )
    }
}

impl std::error::Error for BackfillFailure {}

/// The closed `run` error surface.
///
/// A consumer matches on the variant; no string matching, and no arm that
/// exists only to carry a sentence. Prose state is typed refusals — a pose
/// refusal, a transport refusal at `connect`, and this gap — never
/// `SessionState(String)` / `Subscribe(String)` / `Backfill(String)` arms.
/// A "no consumer attached" arm has no state to name: the hand-off carries the
/// claim and `run` takes it by value, so the rule is refused at the hand-off
/// (`ClaimRefusal`) instead. `Registration` left with the operation (ADR-093
/// D4/D7).
#[derive(Debug)]
pub enum DriverError {
    /// The session's pose does not admit `run` (a concurrent move in flight, a
    /// session that was never connected, or a terminal one).
    Phase(PhaseError),
    /// The `S+1..W` resume backfill failed; the gap is unapplied.
    Backfill(BackfillGap),
    /// The resume backfill failed without an identified `S+1..W` gap; the
    /// payload is the pump's detail, never a fabricated empty range.
    BackfillFailed(BackfillFailure),
    /// The `S..W` span the seed implies is beyond the declared boot-gap bound:
    /// no block range was fetched and no live loop was started. The refusal
    /// names the span, `S`, `W`, the family whose clock chose `S`, and the
    /// inflation path.
    BootGap(BootGapRefusal),
}

impl std::fmt::Display for DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Phase(e) => write!(f, "{e}"),
            Self::Backfill(gap) => write!(f, "{gap}"),
            Self::BackfillFailed(failure) => write!(f, "{failure}"),
            Self::BootGap(refusal) => write!(f, "{refusal}"),
        }
    }
}

impl std::error::Error for DriverError {}

/// Why a crawl attach was refused.
#[derive(Debug)]
pub enum CrawlRefusal {
    /// The session's pose does not admit a crawl (a terminal or tearing-down
    /// session, or a move in flight).
    Pose(PhaseError),
    /// The crawl configuration is invalid, a `Bot` has no construction I/O, or
    /// this driver already holds a crawl.
    Config(CrawlConfigError),
    /// The receipt stream's sink was refused (already attached, or attached
    /// after the stream closed).
    Receipts(degenbot_core::channel_lifecycle::ChannelDecline),
}

impl std::fmt::Display for CrawlRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pose(e) => write!(f, "{e}"),
            Self::Config(e) => write!(f, "{e}"),
            Self::Receipts(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CrawlRefusal {}

/// The session's link block: the first complete block `W` the WS handshake
/// observed, which is the `run` backfill's upper bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Connected {
    /// The first complete WS block (`W`).
    pub link_block: u64,
}

/// What a teardown actually tore down.
///
/// A report, not a `Result`: `close` is total by construction, so there is
/// nothing to refuse. Concurrent callers share ONE completion and all observe
/// this same value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TeardownReport {
    /// The pose the teardown landed the session from.
    pub from: PumpPhase,
    /// How the live loop resolved.
    pub pump: PumpExit,
    /// How the crawl's run resolved.
    pub crawl: CrawlExit,
    /// Where the session's ordered event stream is after the teardown (the
    /// natural end's closure state).
    pub delivery: degenbot_core::channel_lifecycle::ChannelPhase,
}

/// Everything a crawl boot needs beside the configuration.
///
/// The configuration is a value; the two remaining inputs are HANDLES the boot
/// wiring owns: the receipt stream's sink (attached before the run arms, so no
/// receipt races past an unattached channel) and the tick-map arm a
/// head-stamped V3/V4 construction reads. A standalone consumer supplies
/// neither and reads the summary off the controller instead.
pub struct CrawlBoot {
    /// The resolved crawl configuration.
    pub config: CrawlConfig,
    /// The receipt consumer's sink, or `None` for a summary-only consumer.
    pub receipts: Option<tokio::sync::mpsc::UnboundedSender<CrawlReceipt>>,
    /// The snapshot tick-map arm — a handle SOURCE the crawl asks once per unit
    /// (`None` = construction reads no tick maps).
    pub snapshot: Option<Arc<dyn SnapshotArm>>,
    /// Whether the run performs its automatic startup sweep.
    pub startup_discovery: bool,
}

impl CrawlBoot {
    /// A boot over one configuration, with no receipt consumer and no tick-map
    /// arm.
    #[must_use]
    pub fn new(config: CrawlConfig) -> Self {
        Self {
            config,
            receipts: None,
            snapshot: None,
            startup_discovery: true,
        }
    }

    /// Select operator-only mode by disabling the automatic startup sweep.
    #[must_use]
    pub fn with_startup_discovery(mut self, startup_discovery: bool) -> Self {
        self.startup_discovery = startup_discovery;
        self
    }

    /// Attach the receipt consumer's sink.
    #[must_use]
    pub fn with_receipts(
        mut self,
        receipts: tokio::sync::mpsc::UnboundedSender<CrawlReceipt>,
    ) -> Self {
        self.receipts = Some(receipts);
        self
    }

    /// Attach a FIXED snapshot handle: every unit's ask clones it.
    #[must_use]
    pub fn with_db(mut self, db: Option<Arc<dyn degenbot_db::snapshot::TickMapDb>>) -> Self {
        self.snapshot = db.map(|db| Arc::new(Some(db)) as Arc<dyn SnapshotArm>);
        self
    }

    /// Attach a live arm, whose handle the owner may withdraw while the crawl
    /// runs — the process's own snapshot slot rather than a clone held here.
    #[must_use]
    pub fn with_snapshot_arm(mut self, arm: Arc<dyn SnapshotArm>) -> Self {
        self.snapshot = Some(arm);
        self
    }
}

/// A test-only hold inside a lifecycle move's in-flight window.
///
/// The window is otherwise a live WS handshake or a live backfill await; the
/// hold lets a test cancel a move exactly where a dropping consumer would.
#[cfg(test)]
pub struct InFlightHold {
    /// Dropping the hold releases the held move (a dropped sender resolves the
    /// receiver's await), which is exactly how a test lets a move unwind.
    _release: tokio::sync::oneshot::Sender<()>,
}

/// A test-only injected failure of `connect`'s fallible step.
///
/// `BlockPump::subscribe` dials a live WS endpoint, so its failure returns have
/// no in-process double. Both shapes leave the same thing to prove: the session
/// lands back on `Detached`, from which a retry is legal.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectFault {
    /// The WS handshake failed (`BlockPump::subscribe` returned `Err`).
    Handshake,
    /// The session opened but handed back no WS stream.
    NoStream,
}

#[cfg(test)]
impl ConnectFault {
    pub(crate) fn refusal(self) -> SubscribeRefusal {
        match self {
            Self::Handshake => SubscribeRefusal::Handshake {
                source: "injected: the WS handshake failed".to_string(),
            },
            Self::NoStream => SubscribeRefusal::NoStream,
        }
    }
}

/// The live loop's one exit door, for the crate's stand-in loops: every way a
/// seeded body can end — a return or a panic unwind — publishes the pump-exit
/// fact exactly as the production loop's own guard does.
#[cfg(test)]
struct SeededExitGuard(Arc<dyn PumpControl>);

#[cfg(test)]
impl Drop for SeededExitGuard {
    fn drop(&mut self) {
        self.0.on_pump_ended();
    }
}

/// The live loop's landing guard: the ONE writer of a pump-returned end fact, on
/// the loop's own task.
///
/// A return lands the fact the loop's own evidence supports
/// ([`SessionEnd::pump_returned`], which the pump's stall observation outranks).
/// A panic unwind or an aborted task drops the guard instead, and that drop is
/// the loud [`SessionEnd::pump_lost`] landing: a loop that never returned is
/// never a clean finish.
struct LoopLanding {
    session_end: Arc<SessionEndSlot>,
    stall: Arc<Mutex<Option<SessionEndFacts>>>,
    landed: bool,
}

impl LoopLanding {
    fn armed(
        session_end: &Arc<SessionEndSlot>,
        stall: &Arc<Mutex<Option<SessionEndFacts>>>,
    ) -> Self {
        Self {
            session_end: Arc::clone(session_end),
            stall: Arc::clone(stall),
            landed: false,
        }
    }

    /// The loop returned: record the end its own evidence supports, consuming the
    /// liveness observation it carried.
    fn land(mut self) {
        self.landed = true;
        let stall = self.stall.lock().take().and_then(|facts| facts.current());
        record_end(&self.session_end, SessionEnd::pump_returned(stall));
    }
}

impl Drop for LoopLanding {
    fn drop(&mut self) {
        if !self.landed {
            record_end(&self.session_end, SessionEnd::pump_lost());
        }
    }
}

/// Record one terminal observation into the session's ONE end slot, reporting a
/// losing offer so a duplicate terminal write is visible.
fn record_end(slot: &SessionEndSlot, end: SessionEnd) -> SessionEndWrite {
    let write = slot.record(end);
    if let SessionEndWrite::Retained(held) = write {
        diag!(
            domain = pump,
            offered = end.name(),
            retained = held.name(),
            "EngineDriver: a session-end observation arrived after the session ended; the retained fact stands"
        );
    }
    write
}

/// A construction-time session seed: a session value built in a pose a test
/// cannot reach without a live WS endpoint.
///
/// This is a CONSTRUCTOR, not a poke: it builds a whole session value (pose plus
/// the payload that pose owns) and installs it, so a test exercises the real
/// move protocol from there on.
#[cfg(test)]
#[expect(
    clippy::large_enum_variant,
    reason = "a seed carries the pump it seeds the pose with; one value at a time"
)]
pub enum SessionSeed {
    /// A connected session: `Subscribed` owning a local pump and a scripted
    /// stream.
    Connected {
        /// The local pump the resume move will drive.
        pump: BlockPump,
        /// The first complete block `W`.
        first_block: u64,
        /// The scripted WS stream.
        stream: futures_util::stream::BoxStream<'static, WsEvent>,
    },
    /// A live-loop pose over a stand-in loop body. The driver wraps the body in
    /// the same exit guard production uses, so the exit edge is exercised.
    Running(futures_util::future::BoxFuture<'static, ()>),
}

/// The public Rust driver seam above the engine's one stage seam (ADR-093 D1).
///
/// Composes the shared `Bot`, the public `EngineStages`, the reorg coordinator,
/// the shutdown flag, the verify home, the hub, and the ONE private session.
pub struct EngineDriver {
    /// The shared per-chain orchestrator (ADR-006 D4).
    bot: Arc<Bot>,
    /// The engine's ONE public seam (ADR-049). Every engine touch crosses it.
    stages: Arc<EngineStages>,
    /// The per-event reorg coordinator (ADR-006 D4).
    reorg_coordinator: Arc<ReorgCoordinator>,
    /// The cooperative shutdown flag shared with the pump.
    shutdown: Arc<AtomicBool>,
    /// The session: the pose, the payloads it owns, the crawl's teardown pair,
    /// and the completion broadcast. ONE owner.
    session: Arc<PumpSession>,
    /// The session's ONE consumer hand-off, taken by
    /// [`Self::claim_consumer`] exactly once. Filed at assembly so the stream
    /// closes with the driver that produced it.
    consumer: Mutex<Option<EventHandoff>>,
    /// The pump-completion receiver. Cloned per `wait_pump_finished` waiter; a
    /// clone created before OR after completion still resolves.
    pump_finished_rx: watch::Receiver<bool>,
    /// The pose-independent Verify lifecycle (ADR-093 D4).
    verify: Arc<VerifyLifecycle>,
    /// The engine host's process-lifetime event hub.
    hub: Arc<Hub>,

    /// The hub's one CLAIMED head source, when this session's pump owns it: the
    /// pump's accepted-header edge publishes every accepted header into it.
    /// `None` when a host-side watch or poller owns the claim, so this pump
    /// publishes nothing beside it.
    head_source: Option<HeadSender>,
    /// The one teardown's completion, shared by every `close` caller.
    close: tokio::sync::Mutex<Option<TeardownReport>>,
    /// The session's ONE end fact: `Running` until one terminal observation
    /// lands, then write-once. Every end reader asks this instead of folding the
    /// pose with the pump's own facts ([`Self::session_end`]).
    session_end: Arc<SessionEndSlot>,
    /// The policy this boot states for the span its seed implies, derived once
    /// at assembly from the typed config (`boot.max_boot_gap` and
    /// `boot.gap_override`). One enum, so the load-unarmed and loud-recovery
    /// policies are one match arm away.
    boot_gap: BootGapPolicy,
    /// The pump's independent liveness observation — the ONE input the loop's
    /// landing fold consumes. `run` installs the live pump's channel and the
    /// landing takes it, so no stall fact is read after the session ends.
    stall_observation: Arc<Mutex<Option<SessionEndFacts>>>,
    /// Test-only injected failure for the next `connect`.
    #[cfg(test)]
    connect_fault: Mutex<Option<ConnectFault>>,
    /// Test-only hold inside a connect's in-flight window.
    #[cfg(test)]
    connect_gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    /// Test-only hold inside a run's in-flight window.
    #[cfg(test)]
    run_gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    /// Test-only injected failure of the resume backfill.
    #[cfg(test)]
    backfill_fault: AtomicBool,
}

/// Why driver assembly was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DriverAssemblyError {
    /// A second path-identity owner tried to share one session: two engines in
    /// one session are two path-id spaces, and the session keeps the FIRST
    /// owner, so this driver's paths would be unreachable.
    #[error(
        "a session already has a path-identity owner ({paths} path(s) refused): this engine's paths are unreachable from the session because the session answers with the first engine's path ids"
    )]
    PathOwnerAlreadyInstalled {
        /// How many paths the refused owner carried.
        paths: usize,
    },
}

/// Bind the session's path-identity owner to the engine this driver drives.
///
/// A driver's `Bot` IS the session, and this driver's `EngineStages` is the
/// session's only path registry, so composition is the one place both halves
/// are in hand. A second install is a TYPED REFUSAL, never a log-and-ignore:
/// two engines in one session are two path-id spaces.
fn install_session_path_owner(bot: &Bot, stages: &EngineStages) -> Result<(), DriverAssemblyError> {
    bot.session_registry()
        .install_path_objects(stages.session_path_objects())
        .map_err(|refused| DriverAssemblyError::PathOwnerAlreadyInstalled {
            paths: refused.path_count(),
        })
}

/// The boot-gap policy the typed config declares: `boot.max_boot_gap` is the
/// span a resume accepts as a warm start, and `boot.gap_override` is the
/// operator's explicit recovery declaration — spelled on the command line
/// (`--boot-gap-override` -> `flag`) or in the environment (`env`) — which
/// accepts a wider span and records the argument that did.
///
/// One derivation: the configuration loader is the only reader of those keys,
/// so a boot's policy cannot drift from what the operator declared.
#[must_use]
pub(crate) fn boot_gap_policy(cfg: &degenbot_config::BotConfig) -> BootGapPolicy {
    match cfg.boot.gap_override {
        degenbot_config::schema::BootGapOverride::Off => BootGapPolicy::Declared {
            max_gap: cfg.boot.max_boot_gap,
        },
        degenbot_config::schema::BootGapOverride::Flag => BootGapPolicy::RecoveryOverride {
            declared_by: OverrideSource::Flag,
        },
        degenbot_config::schema::BootGapOverride::Env => BootGapPolicy::RecoveryOverride {
            declared_by: OverrideSource::Env,
        },
    }
}

/// Unwrap an assembled driver in the infallible constructors: a refused
/// assembly is a loud panic there, while callers that must handle it use the
/// `try_*` constructors.
#[expect(
    clippy::expect_used,
    reason = "the infallible constructors are single-owner composition; a second path owner is refused loudly and the try_* constructors carry the typed error"
)]
fn expect_assembled(result: Result<EngineDriver, DriverAssemblyError>) -> EngineDriver {
    result.expect("driver assembly refused: a second path-identity owner cannot share the session")
}

/// Log the pump task's exit fact. Every arm leaves a line, including the
/// join-error arm (a live loop that panicked or was cancelled), so a clean
/// teardown log never stands in for a task that never returned.
fn log_pump_exit(pump: PumpExit) {
    match pump {
        PumpExit::Cooperative => op_info!(
            domain = pump,
            grace_ms = pump_stop_grace_ms(),
            "EngineDriver: BlockPump task exited cooperatively on the shutdown flag"
        ),
        PumpExit::NotArmed => op_info!(
            domain = pump,
            "EngineDriver: BlockPump not running (no live loop to join)"
        ),
        PumpExit::Aborted => op_warn!(
            domain = pump,
            phase = LivenessPhase::Aborted.name(),
            grace_ms = pump_stop_grace_ms(),
            "EngineDriver: the pump loop did not unwind inside the grace — last-resort \
             abort (the cooperative close, including the independent liveness clock's \
             stall close, could not land)"
        ),
        PumpExit::JoinError => op_warn!(
            domain = pump,
            grace_ms = pump_stop_grace_ms(),
            "EngineDriver: the BlockPump task ended with a join error — the live loop \
             panicked or was cancelled and never returned a clean exit"
        ),
    }
}

/// The driver's `PhaseError` for one refused move.
fn phase_error(
    method: &'static str,
    required: Option<PumpPhase>,
    decline: PumpDecline,
) -> PhaseError {
    PhaseError {
        method,
        current: decline.current(),
        required,
        detail: decline.to_string(),
    }
}

impl EngineDriver {
    /// Standalone-Rust construction: adopts the shared `Bot` and builds the
    /// stage seam from the caller's typed config (ADR-050 D2).
    ///
    /// # Errors
    ///
    /// [`DriverAssemblyError::PathOwnerAlreadyInstalled`] when the session
    /// already has a path-identity owner (a second engine over one session).
    pub fn try_new(
        bot: Arc<Bot>,
        cfg: &Arc<degenbot_config::BotConfig>,
    ) -> Result<Self, DriverAssemblyError> {
        let stages = Arc::new(EngineStages::with_core_cfg(
            bot.state_arc(),
            cfg,
            bot.active_delta(),
        ));
        Self::try_from_stages_cfg(bot, stages, cfg)
    }

    /// Standalone-Rust construction; fails LOUD on a refused assembly. Callers
    /// that must handle the refusal use [`Self::try_new`].
    #[must_use]
    pub fn new(bot: Arc<Bot>, cfg: &Arc<degenbot_config::BotConfig>) -> Self {
        expect_assembled(Self::try_new(bot, cfg))
    }

    /// Adapter adoption: the caller already built the stage seam (the `PyO3`
    /// wrapper path). The driver mints a private hub, CLAIMS that hub's head
    /// source, mints its session-event pair, and composes; a host-minted hub
    /// uses [`Self::from_stages_with_hub`].
    ///
    /// # Panics
    ///
    /// Panics if the freshly minted private hub's head source is already
    /// claimed. The hub is built here and claimed once, so the first claim is an
    /// invariant of this construction and a panic means that invariant was
    /// violated, not a recoverable construction failure.
    ///
    /// # Errors
    ///
    /// [`DriverAssemblyError::PathOwnerAlreadyInstalled`] when the session
    /// already has a path-identity owner.
    pub fn try_from_stages(
        bot: Arc<Bot>,
        stages: Arc<EngineStages>,
    ) -> Result<Self, DriverAssemblyError> {
        Self::try_from_stages_cfg(bot, stages, degenbot_config::holder::config())
    }

    #[must_use]
    pub fn from_stages(bot: Arc<Bot>, stages: Arc<EngineStages>) -> Self {
        expect_assembled(Self::try_from_stages(bot, stages))
    }

    /// Adapter adoption over a caller's own typed config: the boot-gap policy
    /// is derived from THAT config rather than the installed holder, so an
    /// embedding host's declaration is the one its boot judges spans against.
    fn try_from_stages_cfg(
        bot: Arc<Bot>,
        stages: Arc<EngineStages>,
        cfg: &degenbot_config::BotConfig,
    ) -> Result<Self, DriverAssemblyError> {
        let channels = EngineChannelHandles::new();
        let hub = Arc::new(Hub::new());
        #[expect(
            clippy::expect_used,
            reason = "a fresh private hub's head source is unclaimed by construction; the claim can only fail if this constructor claimed twice"
        )]
        let head_source = Some(
            hub.claim_head_source()
                .expect("a fresh private hub's head source is unclaimed"),
        );
        Self::try_assemble(bot, stages, cfg, hub, channels, head_source)
    }

    /// Adapter adoption against a host-minted hub.
    ///
    /// `attached` is the pair `StrategyHost::mint` produces: the shared hub and
    /// the engine's [`EngineChannelHandles`]. One driver per hub: a hub backs at
    /// most one engine session, and that session's one hand-off is the driver's.
    ///
    /// `head_source` is the hub's claimed head publisher when this driver's pump
    /// owns the clock (the session boot claims it and routes it here); `None`
    /// when another transport owns the clock, so this pump publishes nothing.
    /// The driver never claims: ownership is a routing decision made once, where
    /// the hub is minted.
    ///
    /// # Errors
    ///
    /// [`DriverAssemblyError::PathOwnerAlreadyInstalled`] when the session
    /// already has a path-identity owner.
    pub fn try_from_stages_with_hub(
        bot: Arc<Bot>,
        stages: Arc<EngineStages>,
        attached: HostHub<EngineChannelHandles>,
        head_source: Option<HeadSender>,
    ) -> Result<Self, DriverAssemblyError> {
        let (hub, channels) = attached.into_parts();
        Self::try_assemble(
            bot,
            stages,
            degenbot_config::holder::config(),
            hub,
            channels,
            head_source,
        )
    }

    #[must_use]
    pub fn from_stages_with_hub(
        bot: Arc<Bot>,
        stages: Arc<EngineStages>,
        attached: HostHub<EngineChannelHandles>,
        head_source: Option<HeadSender>,
    ) -> Self {
        expect_assembled(Self::try_from_stages_with_hub(
            bot,
            stages,
            attached,
            head_source,
        ))
    }

    /// Compose a driver over an already-bound hub, its session-event ends, and
    /// the claimed head publisher.
    fn try_assemble(
        bot: Arc<Bot>,
        stages: Arc<EngineStages>,
        cfg: &degenbot_config::BotConfig,
        hub: Arc<Hub>,
        channels: EngineChannelHandles,
        head_source: Option<HeadSender>,
    ) -> Result<Self, DriverAssemblyError> {
        let EngineChannelHandles { session, consumer } = channels;

        // The session's ordered source: ONE producer end for both arms, attached
        // before any caller can claim the consumer end.
        if let Err(e) = stages.attach_session_events(session) {
            op_error!(
                domain = pump,
                %e,
                "EngineDriver: the session event source refused its producer; the stream cannot be claimed"
            );
        }
        install_session_path_owner(&bot, &stages)?;

        let (completion_tx, pump_finished_rx) = watch::channel(false);
        let session = Arc::new(PumpSession::new(completion_tx));
        stages.install_session(Arc::clone(&session));

        let verify_core = stages.core();
        let reorg_coordinator = Arc::new(ReorgCoordinator::new(Arc::clone(&bot)));
        // The session's ONE registration store: the verify home settles its
        // completed pools in it from construction, so every crawl composed
        // below shares the same facts.
        let ledgers = RegistrationLedgerHandle::new();
        Ok(Self {
            bot,
            stages,
            reorg_coordinator,
            shutdown: Arc::new(AtomicBool::new(false)),
            session,
            consumer: Mutex::new(Some(consumer)),
            pump_finished_rx,
            verify: Arc::new(VerifyLifecycle::new(
                verify_core,
                VerifyLifecycleConfig::default(),
                ledgers,
            )),
            hub,
            head_source,
            boot_gap: boot_gap_policy(cfg),
            close: tokio::sync::Mutex::new(None),
            session_end: Arc::new(SessionEndSlot::new()),
            stall_observation: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            connect_fault: Mutex::new(None),
            #[cfg(test)]
            connect_gate: Mutex::new(None),
            #[cfg(test)]
            run_gate: Mutex::new(None),
            #[cfg(test)]
            backfill_fault: AtomicBool::new(false),
        })
    }

    /// State the boot-gap policy this driver's resume judges its `S..W` span
    /// against, explicitly. Assembly already derives it from the typed config
    /// ([`boot_gap_policy`]); this is the seam for a caller that holds a policy
    /// the config cannot express — the load-unarmed arm, and a test stating the
    /// exact policy it asserts against.
    #[must_use]
    pub fn with_boot_gap(mut self, policy: BootGapPolicy) -> Self {
        self.boot_gap = policy;
        self
    }

    /// The hub's claimed head publisher, when this driver's pump owns the
    /// clock. Cloned so a test can publish a head through the session's one
    /// source — the same handle the pump's accepted-header edge uses.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn head_publisher(&self) -> Option<HeadSender> {
        self.head_source.clone()
    }

    /// The shared `BotState` arc (the stage surface's `core` handoff).
    #[must_use]
    pub fn core(&self) -> Arc<StateLock<BotState>> {
        self.stages.core()
    }

    /// The shared `Bot` orchestrator.
    #[must_use]
    pub fn bot(&self) -> &Arc<Bot> {
        &self.bot
    }

    /// The engine's ONE public seam — the observer/registration escape hatch.
    #[must_use]
    pub fn stages(&self) -> &Arc<EngineStages> {
        &self.stages
    }

    /// The session's verify home: the pose-independent Verify lifecycle, its
    /// construction values, its claim window and its verified-pool facts.
    #[must_use]
    pub fn verify(&self) -> &Arc<VerifyLifecycle> {
        &self.verify
    }

    /// The current engine lifecycle phase — derived from the session's pose.
    #[must_use]
    pub fn current_phase(&self) -> PumpPhase {
        self.session.phase()
    }

    /// `true` once the session machine is teardown-bound: `Stopping` from the
    /// close's first statement, `Stopped` when the teardown completes.
    ///
    /// This is the POSE projection — "has teardown begun?" — never the end
    /// cause; a reader asking why the session ended asks
    /// [`Self::session_end`], which is total and already carries the intended
    /// stop.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.current_phase().is_terminal()
    }

    /// The session's ONE end fact: [`SessionEnd::Running`] until a terminal
    /// observation lands, then the cause that ended it.
    #[must_use]
    pub fn session_end(&self) -> SessionEnd {
        self.session_end.current()
    }

    /// Record one terminal observation into the session's ONE end slot.
    ///
    /// The slot's write-once policy is the fact's; this is the funnel that makes
    /// a losing offer visible, so a duplicate terminal write is observable
    /// rather than silently dropped.
    pub(crate) fn record_session_end(&self, end: SessionEnd) -> SessionEndWrite {
        record_end(&self.session_end, end)
    }

    /// The engine host's process-lifetime hub.
    #[must_use]
    pub fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    /// The registered pool id for this pool identity, derived from the shared
    /// `BotState`.
    ///
    /// `None` when no pool with that identity is registered in this session.
    #[must_use]
    pub fn pool_id_for_identity(&self, identity: &PoolIdentity) -> Option<u64> {
        let core = self.stages.core();
        let pool_id = core
            .read_at(LockSite::Registration)
            .pool_id_for_identity(identity);
        pool_id
    }

    /// The snapshot seed block `S` — read from the shared core.
    #[must_use]
    pub fn snapshot_seed_block(&self) -> Option<u64> {
        self.bot
            .state_arc()
            .read_at(LockSite::Pump)
            .snapshot_seed_block()
    }

    /// Store the snapshot seed block `S` on the shared core (the non-DB
    /// snapshot path; the DB path sets it in `Bot::load_snapshot_from_db`).
    pub fn set_snapshot_seed_block(&self, block: Option<u64>) {
        self.bot
            .state_arc()
            .write_at(LockSite::Pump)
            .set_snapshot_seed_block(block);
    }

    /// Await the spawned pump task's completion — cooperative exit, stream end,
    /// abort, or panic.
    ///
    /// The completion is a `watch` broadcast whose terminal state is retained,
    /// so a waiter created before OR after the pump ends resolves promptly
    /// instead of hanging. The pump task owns the channel's only sender;
    /// dropping it (a normal return, or the unwind of a panic) closes the
    /// channel, which `changed()` reports as end-of-stream.
    pub(crate) async fn wait_pump_finished(&self) {
        let mut rx = self.pump_finished_rx.clone();
        loop {
            if *rx.borrow_and_update() {
                return;
            }
            // `Err` = every sender dropped: the pump task ended (normal return
            // or panic). That IS completion.
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// Take the session's consumer hand-off: the ordered event stream AND the
    /// claim that proves a consumer holds it. Once per session.
    ///
    /// # Errors
    ///
    /// [`ClaimRefusal::AlreadyClaimed`] when the session's one hand-off already
    /// happened: the first consumer's stream must not be stranded with a second
    /// producer unaware of it.
    pub fn claim_consumer(&self) -> Result<EventHandoff, ClaimRefusal> {
        self.consumer
            .lock()
            .take()
            .ok_or(ClaimRefusal::AlreadyClaimed)
    }

    /// Open the WS subscriptions and observe the first complete block `W`:
    /// `Detached -> Connecting -> Subscribed`.
    ///
    /// Stops **before** production: no batch flows down a stream no consumer
    /// holds. A handshake failure (or a cancelled connect) lands `Detached`, so
    /// the move stays retryable; an `Abandoned` session refuses it by name.
    ///
    /// # Errors
    ///
    /// [`ConnectRefusal::Pose`] when the pose does not admit the move (including
    /// another lifecycle move in flight), and [`ConnectRefusal::Transport`] when
    /// the WS step fails.
    pub async fn connect(&self, node_ws: &str) -> Result<Connected, ConnectRefusal> {
        let mv = self
            .session
            .take(PumpEvent::SubscribeRequested)
            .map_err(|decline| {
                ConnectRefusal::Pose(phase_error("connect", Some(PumpPhase::Detached), decline))
            })?;

        #[cfg(test)]
        {
            // The guard is dropped at the end of the `let`, never held across the
            // await below (workspace convention: no `parking_lot` guard crosses
            // one).
            let gate = self.connect_gate.lock().take();
            if let Some(gate) = gate {
                // Hold the future inside the in-flight window so a test can cancel
                // it exactly where a dropping consumer would.
                let _ = gate.await;
            }
        }

        let pending = match self.open_ws_session(node_ws).await {
            Ok(pending) => pending,
            Err(refusal) => {
                // The table's failure landing: `Connecting -> Detached`, so the
                // next `connect` is legal again.
                if let Err(landing) = mv.land_empty(PumpEvent::SubscribeFailed) {
                    op_warn!(
                        domain = pump,
                        error = %landing,
                        "EngineDriver: a failed connect could not restore the session to detached"
                    );
                }
                return Err(ConnectRefusal::Transport(refusal));
            }
        };

        let link_block = pending.first_block;
        mv.land_connected(Box::new(pending)).map_err(|decline| {
            ConnectRefusal::Pose(phase_error("connect", Some(PumpPhase::Detached), decline))
        })?;
        Ok(Connected { link_block })
    }

    /// Open the WS session: the ONE fallible step of [`Self::connect`].
    async fn open_ws_session(&self, node_ws: &str) -> Result<ConnectedSession, SubscribeRefusal> {
        #[cfg(test)]
        if let Some(fault) = self.connect_fault.lock().take() {
            return Err(fault.refusal());
        }

        let stage_handlers: Arc<dyn StageHandlers> = self.stages.clone();
        let control: Arc<dyn PumpControl> = self.stages.clone();
        let (pump, state) = BlockPump::subscribe(
            node_ws,
            Arc::clone(&self.bot),
            stage_handlers,
            control,
            Arc::clone(&self.reorg_coordinator),
            Arc::clone(&self.shutdown),
            self.head_source.clone(),
        )
        .await
        .map_err(|source| SubscribeRefusal::Handshake { source })?;

        let SubscribeState {
            first_block,
            combined_stream,
            ..
        } = state;
        let Some(stream) = combined_stream else {
            return Err(SubscribeRefusal::NoStream);
        };
        Ok(ConnectedSession {
            pump,
            first_block,
            stream,
        })
    }

    /// Arm the live loop: `Subscribed -> Resuming -> Running`.
    ///
    /// The driver **owns** the `S+1..W` auto-backfill: it awaits
    /// `BlockPump::backfill_with_drain(W, stream)` synchronously, then spawns the
    /// live loop. Consumers never call `backfill_from_snapshot`.
    ///
    /// The claim is taken BY VALUE: `run` cannot be called without one, so
    /// "a consumer is attached before production starts" is a type fact rather
    /// than an ordering convention.
    ///
    /// # Errors
    ///
    /// - [`DriverError::Phase`] unless the table admits `run` (it requires
    ///   `Subscribed`, and refuses a concurrent move as in flight).
    /// - [`DriverError::Backfill`] when the `S+1..W` backfill fails: the gap is
    ///   UNAPPLIED, so the resume aborts (landing `Abandoned`) rather than
    ///   starting a live loop over stale state; [`DriverError::BackfillFailed`]
    ///   when the failure names no such gap.
    ///
    /// # Cancel safety
    ///
    /// **Committed from the spawn on**: `run` does not own the pump it starts.
    /// Once the live loop is handed to `tokio::spawn`, the spawned task OWNS the
    /// pump; only its `JoinHandle` is stored back into the session's `Running`
    /// pose.
    ///
    /// **Cancel-safe before it, by landing `Abandoned`**: the in-flight window is
    /// the subscribe-state handover and the awaited `backfill_with_drain`.
    /// `run` publishes the table's `Resuming` at the top of that window and arms
    /// a [`SessionMove`](crate::arb_engine::pump_session::SessionMove), whose
    /// `Drop` publishes the table's `ResumeAbandoned` edge — so a future dropped
    /// mid-window lands `Abandoned` (the pump and its WS session died with it)
    /// instead of standing in `Resuming` with nothing left to resume.
    /// `Abandoned` is terminal: `close` is its one exit, and a re-connect is
    /// refused by name.
    ///
    /// A cancel after the `ResumeSpawned` landing is NOT "not running": the live
    /// loop is armed and owned by the `Running` pose.
    pub async fn run(&self, claim: ConsumerClaim) -> Result<(), DriverError> {
        // The claim's work is the attachment proof; consuming it is enough.
        let _ = claim;

        let mut mv = self
            .session
            .take(PumpEvent::ResumeRequested)
            .map_err(|decline| {
                DriverError::Phase(phase_error("run", Some(PumpPhase::Subscribed), decline))
            })?;

        let MovePayload::Connected(pending) = mv.take_payload() else {
            // Unreachable: the table admits `ResumeRequested` only from
            // `Subscribed`, and that pose always owns a connected session.
            debug_assert!(false, "a resume take-out must carry the connected session");
            let _ = mv.land_empty(PumpEvent::ResumeAbandoned);
            return Err(DriverError::Phase(phase_error(
                "run",
                Some(PumpPhase::Subscribed),
                PumpDecline::ResumeRequiresSubscribed {
                    current: self.current_phase(),
                },
            )));
        };
        let ConnectedSession {
            mut pump,
            first_block,
            stream,
        } = *pending;

        #[cfg(test)]
        {
            let gate = self.run_gate.lock().take();
            if let Some(gate) = gate {
                // Hold the future inside the in-flight window so a test can cancel
                // it exactly where a dropping consumer cancels one.
                let _ = gate.await;
            }
        }

        // A refused boot gap lands on the move guard's own abandonment edge — the
        // same `Resuming -> Abandoned` a failed backfill lands, because nothing was
        // applied and no live loop starts.
        let gap = self.backfill_gap(first_block)?;

        // the backfill is SYNCHRONOUS with respect to `run` so the consumer's
        // registration draining the per-pool backfill buffer cannot race it.
        // `backfill_with_drain` also re-injects live events drained during the
        // backfill ahead of the live tail.
        #[cfg(test)]
        let injected = self.backfill_fault.swap(false, Ordering::SeqCst);
        #[cfg(not(test))]
        let injected = false;

        let (backfill_res, combined) = if injected {
            (
                Err(gap.map_or_else(
                    || "injected: the resume backfill failed".to_string(),
                    |gap| {
                        format!(
                            "injected: eth_getLogs failed for blocks {}-{}",
                            gap.from, gap.to
                        )
                    },
                )),
                stream,
            )
        } else {
            pump.backfill_with_drain(first_block, stream).await
        };

        // The gap close's three outcomes decide the resume: `Applied` and
        // `NotNeeded` close the gap, while `StreamEnded` does not — a live
        // stream that died mid-backfill leaves `S+1..=W` unapplied exactly as a
        // failed `getLogs` does, so it takes the same refusal.
        let refusal = match &backfill_res {
            Ok(close) => close.refusal(),
            Err(detail) => Some(detail.clone()),
        };
        let combined = if let Some(detail) = refusal {
            // The gap `S+1..W` is UNAPPLIED, so a live loop from `W` would run
            // over stale pool state: abort the resume instead. The pump and its
            // WS session drop with this early return, exactly as they do on a
            // cancelled resume, so the table's honest landing is the same
            // `Resuming -> Abandoned` edge. The failure itself is the caller's,
            // typed — the pose carries no payload.
            op_error!(
                domain = pump,
                first_block,
                error = %detail,
                "EngineDriver: auto-backfill failed — resume aborted, live loop NOT started (gap not closed)"
            );
            if let Err(landing) = mv.land_empty(PumpEvent::ResumeAbandoned) {
                op_warn!(
                    domain = pump,
                    error = %landing,
                    "EngineDriver: a failed backfill could not land the abandon edge"
                );
            }
            let Some(gap) = gap else {
                // No gap means the failure was not about `S+1..W`: name the
                // failure without inventing an unapplied range.
                return Err(DriverError::BackfillFailed(BackfillFailure { detail }));
            };
            return Err(DriverError::Backfill(gap));
        } else {
            combined
        };

        // Hand the pump's independent liveness channel to the session's end
        // before the loop task takes ownership: the loop's landing consumes it,
        // so a stall its clock reports is the end that landing follows rather
        // than an anonymous pump finish.
        *self.stall_observation.lock() = Some(pump.stall_facts());

        // Arm the completion broadcast: the sender is owned by the spawned task,
        // so wherever the pump ends — cooperative return, stream end, abort, or
        // panic — the sender drops and every `wait_pump_finished` waiter
        // resolves. No explicit send is needed; channel close IS the terminal
        // event (which is also what makes the panic path work).
        let completion = self.session.take_completion();
        let session_end = Arc::clone(&self.session_end);
        let stall_observation = Arc::clone(&self.stall_observation);
        let (launch, parked) = tokio::sync::oneshot::channel();
        let handle = degenbot_core::runtime::get_runtime().spawn(async move {
            let _completion = completion;
            // The loop is armed, not yet launched: it ticks only once the
            // landing installs the pose that owns it, so its one exit edge
            // always lands on a pose the table admits.
            if parked.await.is_err() {
                return;
            }
            // The loop's ONE landing: this task is the only place that sees
            // whether the loop returned or was torn out, so it is the only
            // writer of a pump-returned end fact.
            let landing = LoopLanding::armed(&session_end, &stall_observation);
            pump.run_with_stream(combined, first_block).await;
            landing.land();
        });

        // The landing is the ONLY way the live loop enters the session: a
        // landing the table no longer admits (a close that got there first)
        // aborts the loop instead of installing it.
        mv.land_live(Box::new(LiveLoop::armed(handle, launch)))
            .map_err(|decline| {
                DriverError::Phase(phase_error("run", Some(PumpPhase::Subscribed), decline))
            })?;
        Ok(())
    }

    /// The `S+1..W` range a resume must close, when the snapshot seed is behind
    /// the WS link block.
    ///
    /// The seed/backfill seam: both numbers the boot-gap contract is stated in
    /// are in hand here, so the policy is judged BEFORE any block range is
    /// fetched. A span beyond the declared bound is the recovery path wearing a
    /// warm start's face, and it refuses loudly instead of spending the span.
    fn backfill_gap(&self, link_block: u64) -> Result<Option<BackfillGap>, DriverError> {
        let seed = self.snapshot_seed_block().filter(|seed| *seed != 0);
        let clocks = BootClocks::folded(seed);
        let reading = match self.boot_gap.admit(&clocks, link_block) {
            Ok(reading) => reading,
            Err(refusal) => {
                op_error!(
                    domain = pump,
                    link_block,
                    error = %refusal,
                    "EngineDriver: boot gap refused — no block range fetched, live loop NOT started"
                );
                return Err(DriverError::BootGap(refusal));
            }
        };
        if !reading.is_warm() {
            op_warn!(
                domain = pump,
                gap = %reading,
                "EngineDriver: the resume span is not a warm start"
            );
        }
        let Some(seed) = seed else {
            return Ok(None);
        };
        if link_block == 0 || seed >= link_block {
            return Ok(None);
        }
        Ok(Some(BackfillGap {
            from: seed + 1,
            to: link_block,
        }))
    }

    /// Tear the session down: asynchronous, total from every pose, idempotent,
    /// and shared.
    ///
    /// Concurrent callers join the ONE teardown and each receives the same
    /// [`TeardownReport`]. The teardown requests termination, waits for any
    /// in-flight move to unwind (its guard lands the abandonment edge first),
    /// latches the crawl's stop BEFORE the pump join so both loops unwind at
    /// once, joins each loop under one grace window, drains the walk memo after
    /// the pump is down, closes the event stream exactly once, and publishes
    /// `StopCompleted` last.
    ///
    /// Nothing here parks a runtime: the joins are awaits, so the
    /// `block_on`-inside-the-runtime hazard is unrepresentable. A caller that
    /// must block does it at its own adapter boundary.
    pub async fn close(&self) -> TeardownReport {
        let mut slot = self.close.lock().await;
        if let Some(report) = *slot {
            return report;
        }
        let report = self.teardown().await;
        // The clean-stop chain: a process-global whose drain is a thread join
        // (the simulation JIT's compile workers) is joined here rather than
        // left to process exit. `spawn_blocking` keeps the join off the
        // runtime, and the latch above keeps one clean stop from draining twice.
        if tokio::task::spawn_blocking(degenbot_core::process_exit::drain_clean_stop)
            .await
            .is_err()
        {
            op_warn!(
                domain = pump,
                "the clean-stop teardown chain panicked; the process-exit chain remains the drain"
            );
        }
        *slot = Some(report);
        report
    }

    /// The one teardown body, run under the shared completion latch.
    async fn teardown(&self) -> TeardownReport {
        // The session's end is the owner's stop from this statement on: the fact
        // is written BEFORE the join, so a stall or a losing loop landing that
        // unfolds while the session unwinds cannot re-author it.
        self.record_session_end(SessionEnd::Ended(SessionEndCause::IntendedStop));

        // The table's teardown entry first: it is the machine's own answer to
        // "has teardown begun?", which every guard (and `is_stopped`) reads.
        let mut mv = match self.session.take(PumpEvent::Stop) {
            Ok(mv) => mv,
            Err(decline) => {
                // `Stop` never declines; a decline means the machine is corrupt.
                op_error!(domain = pump, %decline, "EngineDriver: the teardown entry declined");
                return TeardownReport {
                    from: self.current_phase(),
                    pump: PumpExit::NotArmed,
                    crawl: CrawlExit::None,
                    delivery: self.stages.session_event_source().phase(),
                };
            }
        };
        let from = mv.from();
        let payload = mv.take_payload();
        mv.release();

        let delivery = self.stages.session_event_source().phase();
        let MovePayload::Teardown(mut teardown) = payload else {
            debug_assert!(false, "a stop take-out must carry the teardown payload");
            return TeardownReport {
                from,
                pump: PumpExit::NotArmed,
                crawl: CrawlExit::None,
                delivery,
            };
        };

        if from.is_terminal() {
            // Another close owns (or owned) the teardown: this caller reports
            // the same facts rather than tearing down twice.
            teardown.latch_crawl();
            let (pump, crawl) = teardown.join(PUMP_STOP_GRACE).await;
            return TeardownReport {
                from,
                pump,
                crawl,
                delivery,
            };
        }

        // Request termination, then wait for any in-flight move to unwind: its
        // landing declines against the teardown pose and its guard aborts
        // whatever it could not install.
        self.shutdown.store(true, Ordering::Relaxed);
        self.session.wait_for_moves().await;

        // Latch the crawl's stop BEFORE the pump join, so both loops unwind at
        // once: the crawl stops submitting and drains its window while the pump
        // walks its own tick.
        teardown.latch_crawl();

        if let Some(crawl) = teardown.crawl.as_ref() {
            op_info!(
                domain = pump,
                grace_ms = pump_stop_grace_ms(),
                crawl = ?crawl.handle.state(),
                "EngineDriver: crawl stop latched before the pump join"
            );
        }
        let (pump, crawl) = teardown.join(PUMP_STOP_GRACE).await;
        log_pump_exit(pump);

        // Final WalkMemo stats drain: the pump is down and no further cycle can
        // advance an epoch, so drain the LAST epoch's counters here — no boundary
        // will. Inert unless the memo recorded activity.
        self.stages.drain_walk_memo_final();

        // Close the stream exactly once — the natural end's one owner.
        self.stages.close_delivery_channels();
        let delivery = self.stages.session_event_source().phase();

        // `StopCompleted` last: nothing above this line may still publish.
        if let Err(decline) = self.session.complete_close() {
            op_warn!(
                domain = pump,
                %decline,
                "EngineDriver: the teardown could not land StopCompleted"
            );
        }
        TeardownReport {
            from,
            pump,
            crawl,
            delivery,
        }
    }

    /// Configure a crawl over this driver's `Bot` and boot it.
    ///
    /// The DRIVER boots the crawl: it composes the host from the driver's own
    /// `Bot` (whose `ConstructionIo` the shell attached at boot time), attaches
    /// the receipt stream's sink, spawns [`CrawlController::run`], and hands the
    /// run future's `JoinHandle` to the session, so ONE [`Self::close`] tears
    /// both loops down under one grace window. The caller keeps the controller —
    /// the operator surface and the summary render — and nothing else.
    ///
    /// # Errors
    ///
    /// [`CrawlRefusal::Pose`] when the session does not admit an attach (it is
    /// gone or tearing down — the §1.3(b) regression), and
    /// [`CrawlRefusal::Config`] for an invalid configuration, a `Bot` with no
    /// construction I/O, or a driver that already holds a crawl.
    #[expect(clippy::result_large_err)]
    pub fn begin_crawl(
        self: &Arc<Self>,
        config: CrawlConfig,
    ) -> Result<Arc<CrawlController>, CrawlRefusal> {
        self.begin_crawl_with(CrawlBoot::new(config))
    }

    /// Boot a crawl with the boot's receipt sink and tick-map arm attached.
    ///
    /// # Errors
    ///
    /// As [`Self::begin_crawl`].
    #[expect(clippy::result_large_err)]
    pub fn begin_crawl_with(
        self: &Arc<Self>,
        boot: CrawlBoot,
    ) -> Result<Arc<CrawlController>, CrawlRefusal> {
        // The attach is a SESSION MOVE: the table answers legality, so a crawl
        // cannot be booted over a session that is gone or tearing down.
        let mv = self
            .session
            .take(PumpEvent::CrawlAttached)
            .map_err(|decline| CrawlRefusal::Pose(phase_error("crawl", None, decline)))?;

        let CrawlBoot {
            config,
            receipts,
            snapshot,
            startup_discovery,
        } = boot;

        let io = self.bot.construction_io_arc().ok_or(CrawlRefusal::Config(
            CrawlConfigError::MissingConstructionIo,
        ))?;

        // The crawl is one ADAPTER over Registration admission: it contributes
        // its candidate source, its loop and its measurement, and the admission
        // is composed here from the capability handles this session owns.
        let admission = Arc::new(RegistrationAdmission::new(
            Arc::clone(&self.bot),
            io,
            Arc::clone(&self.stages),
            Arc::clone(&self.verify),
            self.verify().ledger(),
            Arc::new(CrawlFlights::new()),
            Arc::new(config.admission_settings()),
        ));
        let host = CrawlHost {
            admission,
            snapshot,
        };
        let controller = CrawlController::attach(host, config).map_err(CrawlRefusal::Config)?;
        if let Some(tx) = receipts {
            controller
                .attach_receipts(tx)
                .map_err(CrawlRefusal::Receipts)?;
        }

        let runner = Arc::clone(&controller);
        let run = degenbot_core::runtime::get_runtime().spawn(async move {
            // The run's own answer is recorded on the controller (readable after
            // end-of-stream); the join handle reports only a panic.
            let _ = runner.run_with_discovery(startup_discovery).await;
        });

        mv.land_crawl(Box::new(CrawlTeardown {
            handle: CrawlHandle::new(Arc::clone(&controller)),
            run,
        }))
        .map_err(|decline| CrawlRefusal::Pose(phase_error("crawl", None, decline)))?;
        Ok(controller)
    }

    /// The crawl's narrowed teardown edge, for a caller that must read the run's
    /// join fact without stopping it.
    #[must_use]
    pub fn crawl_handle(&self) -> Option<CrawlHandle> {
        self.session.crawl_edge()
    }
}

/// Name teardown paths that bypass
/// [`EngineDriver::close`]. If the session still holds an armed live loop at
/// drop time, unwinding tore down the driver without calling `close()` — the
/// silent-exit shape this exists to catch. Leveling: only the bypassed-close
/// shape is WARN; a post-close drop is the healthy path every session takes at
/// exit.
impl Drop for EngineDriver {
    fn drop(&mut self) {
        if self.current_phase().live_loop_armed() {
            op_warn!(
                domain = pump,
                pump_task_still_armed = true,
                "EngineDriver dropped WITHOUT close() — unwind bypassed graceful shutdown"
            );
        } else {
            diag!(
                domain = pump,
                pump_task_still_armed = false,
                "EngineDriver dropped after close()"
            );
        }
    }
}

#[cfg(any(test, feature = "test-fixtures"))]
impl EngineDriver {
    fn local_pump_for_fixture(&self) -> BlockPump {
        let stage_handlers: Arc<dyn StageHandlers> = self.stages.clone();
        let control: Arc<dyn PumpControl> = self.stages.clone();
        BlockPump::for_test(
            Arc::clone(&self.bot),
            stage_handlers,
            control,
            Arc::clone(&self.reorg_coordinator),
            mock_provider(),
            Arc::clone(&self.shutdown),
        )
    }

    /// Seed a whole `Subscribed` session over a local pump and scripted events.
    ///
    /// Compiled for in-crate tests and for downstream consumers that enable
    /// `test-fixtures` through their dev-dependencies. The seed changes only
    /// construction: every later move uses the production session protocol.
    pub fn seed_connected_for_test(&self, first_block: u64, events: Vec<WsEvent>) {
        use futures_util::StreamExt;

        let stream = futures_util::stream::iter(events).boxed();
        self.session
            .seed_connected_for_test(Box::new(ConnectedSession {
                pump: self.local_pump_for_fixture(),
                first_block,
                stream,
            }));
    }
}

// ── the crate's own construction-time seams (test builds only) ─────────────

#[cfg(test)]
impl EngineDriver {
    /// A local pump over this driver's own seams: no WS endpoint, no dial.
    pub(crate) fn local_pump_for_test(&self) -> BlockPump {
        self.local_pump_for_fixture()
    }

    /// Hand the driver the pump liveness observation a running `run` installs, so
    /// a test can drive the loop's landing fold without a live pump loop. A
    /// seeded body's landing consumes it exactly as the production landing does.
    pub(crate) fn seed_stall_facts_for_test(&self, facts: SessionEndFacts) {
        *self.stall_observation.lock() = Some(facts);
    }

    /// Build the session in a pose a test cannot reach without a live WS
    /// endpoint — a whole session VALUE (pose plus the payload it owns), never a
    /// field poke.
    pub(crate) fn seed_session_for_test(&self, seed: SessionSeed) {
        match seed {
            SessionSeed::Connected {
                pump,
                first_block,
                stream,
            } => self
                .session
                .seed_connected_for_test(Box::new(ConnectedSession {
                    pump,
                    first_block,
                    stream,
                })),
            SessionSeed::Running(body) => {
                let control: Arc<dyn PumpControl> = self.stages.clone();
                // The completion broadcast is owned by the loop while it runs,
                // exactly as production hands it over: the channel's close is the
                // completion signal, so a panic completes too.
                let completion = self.session.take_completion();
                let session_end = Arc::clone(&self.session_end);
                let stall_observation = Arc::clone(&self.stall_observation);
                let (launch, parked) = tokio::sync::oneshot::channel();
                let handle = degenbot_core::runtime::get_runtime().spawn(async move {
                    let _completion = completion;
                    // Armed, not launched: a body that ran before its pose was
                    // installed would publish its exit into an in-flight pose.
                    if parked.await.is_err() {
                        return;
                    }
                    // The same one exit door production uses: every return from a
                    // live loop — normal, early, or a panic unwind — publishes
                    // the pump-exit fact.
                    let _guard = SeededExitGuard(control);
                    // The same ONE landing fact production records, over the
                    // seeded liveness observation.
                    let landing = LoopLanding::armed(&session_end, &stall_observation);
                    body.await;
                    landing.land();
                });
                self.session
                    .seed_running_for_test(Box::new(LiveLoop::armed(handle, launch)));
            }
        }
    }

    /// Inject the next `connect`'s failure shape.
    pub(crate) fn inject_connect_fault_for_test(&self, fault: ConnectFault) {
        *self.connect_fault.lock() = Some(fault);
    }

    /// Hold `connect` inside its in-flight window until the hold releases.
    pub(crate) fn hold_connect_in_flight_for_test(&self) -> InFlightHold {
        let (tx, rx) = tokio::sync::oneshot::channel();
        *self.connect_gate.lock() = Some(rx);
        InFlightHold { _release: tx }
    }

    /// Hold `run` inside its in-flight window until the hold releases.
    pub(crate) fn hold_run_in_flight_for_test(&self) -> InFlightHold {
        let (tx, rx) = tokio::sync::oneshot::channel();
        *self.run_gate.lock() = Some(rx);
        InFlightHold { _release: tx }
    }

    /// Make the next resume backfill fail.
    pub(crate) fn inject_backfill_fault_for_test(&self) {
        self.backfill_fault.store(true, Ordering::SeqCst);
    }

    /// Attach a crawl's teardown pair through the session's `CrawlAttached` move
    /// — the crate-test construction seam for a controller a test builds itself
    /// (the boot wiring's `begin_crawl_with` composes the host; a fixture needs a
    /// scripted seat instead).
    ///
    /// # Errors
    ///
    /// [`CrawlRefusal`] when the table does not admit the attach, or the session
    /// already owns a crawl.
    #[cfg(test)]
    #[expect(clippy::result_large_err)]
    pub(crate) fn attach_crawl_teardown_for_test(
        &self,
        controller: &Arc<CrawlController>,
        run: tokio::task::JoinHandle<()>,
    ) -> Result<(), CrawlRefusal> {
        let mv = self
            .session
            .take(PumpEvent::CrawlAttached)
            .map_err(|decline| CrawlRefusal::Pose(phase_error("crawl", None, decline)))?;
        mv.land_crawl(Box::new(CrawlTeardown {
            handle: CrawlHandle::new(Arc::clone(controller)),
            run,
        }))
        .map_err(|decline| CrawlRefusal::Pose(phase_error("crawl", None, decline)))?;
        Ok(())
    }
}

/// An alloy mock-transport provider (never hit on the no-RPC test paths).
#[cfg(any(test, feature = "test-fixtures"))]
fn mock_provider() -> Arc<degenbot_rpc::provider::AlloyProvider> {
    mock_provider_and_asserter().0
}

/// [`mock_provider`] plus the `Asserter`, so a test can queue the exact RPC
/// response a backfill will consume.
#[cfg(any(test, feature = "test-fixtures"))]
fn mock_provider_and_asserter() -> (
    Arc<degenbot_rpc::provider::AlloyProvider>,
    alloy::transports::mock::Asserter,
) {
    use alloy::network::Ethereum as NetEth;
    use alloy::providers::{Provider, ProviderBuilder};
    use alloy::rpc::client::ClientBuilder;
    use alloy::transports::mock::{Asserter, MockTransport};
    let asserter = Asserter::new();
    let client = ClientBuilder::default().transport(MockTransport::new(asserter.clone()), true);
    let dyn_provider = ProviderBuilder::new().connect_client(client).erased();
    (
        Arc::new(degenbot_rpc::provider::AlloyProvider::from_provider(
            Arc::new(dyn_provider) as Arc<dyn Provider<NetEth>>,
        )),
        asserter,
    )
}
#[cfg(test)]
#[expect(clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::arb_engine::crawl::controller::{CrawlState, CrawlUnitFuture, CrawlUnitSeat};
    use crate::arb_engine::crawl::discovery::{CrawlDiscoveryError, DiscoverySource, Edition};
    use crate::arb_engine::crawl::policy::CrawlPathPolicy;
    use crate::arb_engine::BlockNotification;
    use crate::bot_core::construction_io::{ConstructionIo, NoDb, RpcConstruction};
    use crate::bot_core::verification_retry::RetryPolicy;
    use crate::bot_core::ConstructionRoute;
    use alloy::primitives::{address, Bytes, U256};
    use degenbot_core::channel_lifecycle::ChannelPhase;
    use degenbot_db::PathGraphData;
    use degenbot_pathfinding::PoolKind;
    use futures_util::StreamExt;
    use hashbrown::{HashMap, HashSet};
    use tokio::sync::Notify;

    fn runtime() -> &'static tokio::runtime::Runtime {
        degenbot_core::runtime::get_runtime()
    }

    /// Build an offline driver over a fresh `Bot` + `EngineStages`.
    fn driver_for_test() -> EngineDriver {
        let bot = Arc::new(Bot::new(1));
        let stages = Arc::new(EngineStages::with_core(bot.state_arc(), bot.active_delta()));
        EngineDriver::from_stages(bot, stages)
    }

    #[test]
    fn new_driver_starts_detached() {
        let driver = driver_for_test();
        assert_eq!(driver.current_phase(), PumpPhase::Detached);
        assert!(!driver.is_stopped());
        assert!(!driver.current_phase().live_loop_armed());
    }

    #[test]
    fn a_host_minted_hub_wires_one_driver() {
        use crate::connector_index::V2ConnectorIndex;
        use crate::strategy_host::StrategyHost;
        use degenbot_substrate::nonce::NonceAuthority;
        use degenbot_substrate::route_registry::RouteRegistry;

        let (host, attached) = StrategyHost::mint(
            Arc::new(RouteRegistry::new(V2ConnectorIndex::default())),
            Arc::new(NonceAuthority::new(7)),
            EngineChannelHandles::new(),
        );

        let bot = Arc::new(Bot::new(1));
        let stages = Arc::new(EngineStages::with_core(bot.state_arc(), bot.active_delta()));
        let head_source = host.hub().claim_head_source().ok();
        let driver = EngineDriver::from_stages_with_hub(bot, stages, attached, head_source);

        assert!(
            Arc::ptr_eq(host.hub(), driver.hub()),
            "the driver attached to the host-minted hub, not a private one"
        );
        // The stream the driver hands out must have the stages' live producer
        // behind it: an orphaned stream (its sender dropped) resolves `recv`
        // immediately, while a wired one stays pending until `close` closes it.
        let (mut stream, _claim) = driver.claim_consumer().expect("the hand-off").split();
        assert!(
            futures_util::FutureExt::now_or_never(stream.recv()).is_none(),
            "the host-minted stream has a live producer wired to it"
        );
        runtime().block_on(driver.close());
        let end = runtime().block_on(async { stream.recv().await });
        assert!(
            end.is_none(),
            "the host-minted stream closes with its driver"
        );
    }

    /// A boot-gap declaration loaded through the same layered loader a boot
    /// uses: `cli` is the layer the `--boot-gap-override` argument lands on,
    /// `env` is the environment seam (never the process environment), and the
    /// schema supplies every key neither layer names.
    fn boot_gap_config(cli: &[(&str, &str)], env: &[(&str, &str)]) -> degenbot_config::BotConfig {
        let mut loader = degenbot_config::BotConfigLoader::new().with_env(Box::new(
            degenbot_config::MapEnv::new(
                env.iter()
                    .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                    .collect(),
            ),
        ));
        for (key, value) in cli {
            loader = loader.with_cli(*key, *value);
        }
        loader
            .load()
            .expect("the boot-gap keys are declared schema keys")
            .config
    }

    /// The schema-default declaration: the small-gap bound, no override.
    fn declared_small_gap() -> BootGapPolicy {
        boot_gap_policy(&boot_gap_config(&[], &[]))
    }

    /// The 27_781-block span the recovery measurement recorded: recovery work no
    /// declared small-gap bound covers.
    fn rvgia4_span() -> BootClocks {
        BootClocks::folded(Some(26_537_712))
    }

    #[test]
    fn the_measured_two_block_boot_gap_backfills_and_warms() {
        let driver = driver_for_test().with_boot_gap(declared_small_gap());
        driver.set_snapshot_seed_block(Some(26_565_498));
        let gap = driver
            .backfill_gap(26_565_500)
            .expect("a two-block tip advance is the measured warm start")
            .expect("the tip advanced, so the resume closes the gap");
        assert_eq!(gap.from, 26_565_499);
        assert_eq!(gap.to, 26_565_500);
    }

    #[test]
    fn a_boot_gap_beyond_the_bound_refuses_before_fetching() {
        let driver = driver_for_test().with_boot_gap(declared_small_gap());
        driver.set_snapshot_seed_block(Some(26_537_712));
        let Err(DriverError::BootGap(refusal)) = driver.backfill_gap(26_565_493) else {
            unreachable!("a 27_781-block resume span is not a warm start")
        };
        assert_eq!(refusal.reading.span, 27_781);
        let text = refusal.to_string();
        for named in [
            "27781",
            "S=26537712",
            "W=26565493",
            "boot gap contract",
            degenbot_pool_updater::boot_gap::BOOT_GAP_OVERRIDE_FLAG,
        ] {
            assert!(text.contains(named), "{named} missing from {text}");
        }
    }

    #[test]
    fn an_env_declared_override_loads_the_wide_span_as_recovery() {
        let declared = boot_gap_config(
            &[],
            &[(
                degenbot_pool_updater::boot_gap::BOOT_GAP_OVERRIDE_ENV,
                "env",
            )],
        );
        let driver = driver_for_test().with_boot_gap(boot_gap_policy(&declared));
        driver.set_snapshot_seed_block(Some(26_537_712));
        let gap = driver
            .backfill_gap(26_565_493)
            .expect("the operator declared the recovery")
            .expect("the declared span is still closed");
        assert_eq!(gap.from, 26_537_713);
        assert_eq!(gap.to, 26_565_493);
    }

    #[test]
    fn the_declared_bound_is_the_typed_key() {
        assert_eq!(
            boot_gap_policy(&degenbot_config::BotConfig::default()),
            BootGapPolicy::Declared {
                max_gap: degenbot_pool_updater::boot_gap::DEFAULT_MAX_BOOT_GAP,
            },
            "the schema default is the declared small-gap bound"
        );
        let wide = boot_gap_policy(&boot_gap_config(&[("boot.max_boot_gap", "27781")], &[]));
        let reading = wide
            .admit(&rvgia4_span(), 26_565_493)
            .expect("a bound the operator widened covers the span it names");
        assert_eq!(reading.span, 27_781);
        assert!(reading.is_warm());
        assert!(
            boot_gap_policy(&boot_gap_config(&[], &[]))
                .admit(&rvgia4_span(), 26_565_493)
                .is_err(),
            "the declared default still refuses that span"
        );
    }

    #[test]
    fn each_override_spelling_records_the_argument_that_declared_it() {
        let flag = boot_gap_policy(&boot_gap_config(&[("boot.gap_override", "flag")], &[]));
        assert_eq!(
            flag,
            BootGapPolicy::RecoveryOverride {
                declared_by: OverrideSource::Flag,
            },
            "the command-line spelling maps onto the typed value"
        );
        let env = boot_gap_policy(&boot_gap_config(
            &[],
            &[(
                degenbot_pool_updater::boot_gap::BOOT_GAP_OVERRIDE_ENV,
                "env",
            )],
        ));
        assert_eq!(
            env,
            BootGapPolicy::RecoveryOverride {
                declared_by: OverrideSource::Env,
            }
        );
        for (policy, argument) in [
            (
                flag,
                degenbot_pool_updater::boot_gap::BOOT_GAP_OVERRIDE_FLAG,
            ),
            (env, degenbot_pool_updater::boot_gap::BOOT_GAP_OVERRIDE_ENV),
        ] {
            let reading = policy
                .admit(&rvgia4_span(), 26_565_493)
                .expect("a declared recovery accepts the span");
            let text = reading.to_string();
            assert!(
                text.contains("DECLARED recovery") && text.contains(argument),
                "{argument} missing from {text}"
            );
        }
    }

    #[test]
    fn a_cold_start_resume_states_no_gap() {
        let driver = driver_for_test().with_boot_gap(declared_small_gap());
        assert_eq!(driver.snapshot_seed_block(), None);
        assert_eq!(
            driver
                .backfill_gap(26_565_500)
                .expect("no seed, no promise"),
            None
        );
    }

    #[test]
    fn snapshot_seed_block_roundtrips_through_the_shared_core() {
        let driver = driver_for_test();
        assert_eq!(driver.snapshot_seed_block(), None);
        driver.set_snapshot_seed_block(Some(123));
        assert_eq!(driver.snapshot_seed_block(), Some(123));
        assert_eq!(
            driver
                .bot()
                .state_arc()
                .read_at(LockSite::Pump)
                .snapshot_seed_block(),
            Some(123)
        );
        driver.set_snapshot_seed_block(None);
        assert_eq!(driver.snapshot_seed_block(), None);
    }

    #[test]
    fn close_is_idempotent_and_lands_stopped() {
        let driver = driver_for_test();
        let first = runtime().block_on(driver.close());
        assert_eq!(first.from, PumpPhase::Detached);
        assert_eq!(driver.current_phase(), PumpPhase::Stopped);
        assert!(driver.is_stopped());
        let second = runtime().block_on(driver.close());
        assert_eq!(second, first, "a repeated close is the same report");
        // And both moves are refused by the table afterwards.
        assert!(matches!(
            runtime().block_on(driver.run(super::tests::mint_claim(&driver))),
            Err(DriverError::Phase(_))
        ));
    }

    /// A claim for a `run` a test drives directly: the session mints one per
    /// hand-off, and the tests that do not read the stream still need one.
    fn mint_claim(driver: &EngineDriver) -> ConsumerClaim {
        let (_stream, claim) = driver
            .claim_consumer()
            .expect("one hand-off per session")
            .split();
        claim
    }

    #[test]
    fn the_driver_stream_closes_with_its_driver() {
        let driver = driver_for_test();
        let (mut stream, _claim) = driver.claim_consumer().expect("the hand-off").split();
        runtime().block_on(driver.close());
        assert!(runtime().block_on(async { stream.recv().await }).is_none());
        assert!(
            runtime().block_on(async { stream.recv().await }).is_none(),
            "a second read stays ended"
        );
    }

    /// A clean stop drains the process clean-stop chain, which is how a
    /// process-global whose drain is a thread join — the simulation JIT's
    /// compile workers — is joined without waiting for exit.
    #[test]
    fn close_drains_the_clean_stop_chain() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static DRAINS: AtomicUsize = AtomicUsize::new(0);
        degenbot_core::process_exit::register_clean_stop("driver-close-test", || {
            DRAINS.fetch_add(1, Ordering::Relaxed);
        });
        let before = DRAINS.load(Ordering::Relaxed);
        let driver = driver_for_test();
        let _ = runtime().block_on(driver.close());
        assert!(
            DRAINS.load(Ordering::Relaxed) > before,
            "the close ran the clean-stop chain: the chain is how a process-global with a \
             thread join is drained before exit"
        );
    }

    fn block(number: u64) -> BlockNotification {
        BlockNotification {
            number,
            timestamp: 0,
            base_fee_per_gas: None,
            gas_used: 0,
            gas_limit: 0,
        }
    }

    fn next_block(stream: &mut SessionStream) -> Option<u64> {
        runtime()
            .block_on(async { stream.recv().await })
            .map(|event| match event {
                SessionEvent::Block(notification) => notification.number,
                SessionEvent::Batch(_) => panic!("the header edge publishes only Block arms"),
            })
    }

    /// The producer is attached at assembly, so a claimed stream always has the
    /// engine's one ordered source behind it: nothing is claimable from a
    /// session whose production does not exist yet.
    #[test]
    fn the_session_producer_is_attached_before_the_consumer_can_run() {
        let driver = driver_for_test();
        assert_eq!(
            driver.stages().session_event_source().phase(),
            ChannelPhase::Open,
            "the engine's producer is attached before any claim"
        );
        driver.stages().session_event_source().send_block(block(12));
        let (mut stream, _claim) = driver.claim_consumer().expect("the hand-off").split();
        assert_eq!(
            next_block(&mut stream),
            Some(12),
            "the event produced before the claim is on the claimed stream"
        );
        runtime().block_on(driver.close());
    }

    /// A refused second hand-off is a refusal only: the first consumer's stream
    /// keeps its live producer and still ends with the driver.
    #[test]
    fn a_refused_second_handoff_leaves_the_first_stream_usable() {
        let driver = driver_for_test();
        let (mut stream, _claim) = driver.claim_consumer().expect("the first hand-off").split();
        assert!(matches!(
            driver.claim_consumer(),
            Err(ClaimRefusal::AlreadyClaimed)
        ));
        driver.stages().session_event_source().send_block(block(21));
        assert_eq!(
            next_block(&mut stream),
            Some(21),
            "the refused claim leaves the first stream's producer wired"
        );
        runtime().block_on(driver.close());
        assert!(
            next_block(&mut stream).is_none(),
            "the first stream still closes with its driver"
        );
    }

    #[test]
    fn close_aborts_an_armed_pump_handle_within_the_grace_watchdog() {
        let driver = driver_for_test();
        let handle = runtime().spawn(std::future::pending::<()>());
        // A stand-in live loop, seeded through the session's own running pose.
        driver.seed_session_for_test(SessionSeed::Running(Box::pin(async {})));
        drop(handle);
        let started = std::time::Instant::now();
        runtime().block_on(driver.close());
        assert_close_returned_within_the_grace_watchdog(started);
        assert!(!driver.current_phase().live_loop_armed());
    }

    #[test]
    fn run_owns_the_backfill_and_spawns_the_live_loop() {
        let driver = driver_for_test();
        let (_stream, claim) = driver.claim_consumer().expect("the hand-off").split();
        driver.seed_session_for_test(SessionSeed::Connected {
            pump: driver.local_pump_for_test(),
            first_block: 100,
            stream: futures_util::stream::pending::<WsEvent>().boxed(),
        });
        runtime()
            .block_on(driver.run(claim))
            .expect("run with a seeded connected session");
        assert_eq!(
            driver.current_phase(),
            PumpPhase::Running,
            "run lands the table's `Subscribed -> Resuming -> Running` chain"
        );
        assert!(driver.current_phase().live_loop_armed());
        // A second run cannot even be attempted: the claim is consumed by value,
        // and the session hands out exactly one (the type-level attachment proof).
        assert!(driver.claim_consumer().is_err());
        runtime().block_on(driver.close());
        assert!(!driver.current_phase().live_loop_armed());
    }

    // ── the crawl's teardown ordering ─────────────────────────────────────

    const CRAWL_BLOCK: u64 = 18_000_000;
    const CRAWL_WETH: alloy::primitives::Address =
        address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    const CRAWL_USDC: alloy::primitives::Address =
        address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    const CRAWL_V4_PM: alloy::primitives::Address =
        address!("3333333333333333333333333333333333333333");
    const CRAWL_V4_OFFSET: u64 = 1 << 32;
    const CRAWL_TOKEN_A: u64 = 1;
    const CRAWL_TOKEN_B: u64 = 2;

    struct UnreachedRpc;

    #[async_trait::async_trait]
    impl RpcConstruction for UnreachedRpc {
        async fn get_block_number(&self) -> Result<u64, degenbot_core::errors::ProviderError> {
            Ok(CRAWL_BLOCK)
        }
        async fn get_block(
            &self,
            _block_number: u64,
        ) -> Result<Option<degenbot_rpc::provider::EthBlock>, degenbot_core::errors::ProviderError>
        {
            Ok(None)
        }
        async fn get_block_timestamp(
            &self,
            _block_number: u64,
        ) -> Result<Option<u64>, degenbot_core::errors::ProviderError> {
            Ok(None)
        }
        async fn get_code(
            &self,
            _address: alloy::primitives::Address,
            _block_number: Option<u64>,
        ) -> Result<Bytes, degenbot_core::errors::ProviderError> {
            Ok(Bytes::new())
        }
        async fn get_balance(
            &self,
            _address: alloy::primitives::Address,
            _block_number: Option<u64>,
        ) -> Result<U256, degenbot_core::errors::ProviderError> {
            Ok(U256::ZERO)
        }
        async fn call(
            &self,
            _to: alloy::primitives::Address,
            _data: Bytes,
            _block_number: Option<u64>,
        ) -> Result<Bytes, degenbot_core::errors::ProviderError> {
            panic!("the crawl fixture's candidates are cheap skips: no construction read is made")
        }
    }

    struct SkipSource {
        data: PathGraphData,
    }

    impl DiscoverySource for SkipSource {
        fn edition(&self) -> Result<Edition, CrawlDiscoveryError> {
            Ok(Edition::default())
        }
        fn resolve_token_ids(
            &self,
            _addresses: &[alloy::primitives::Address],
        ) -> Result<HashMap<alloy::primitives::Address, u64>, CrawlDiscoveryError> {
            Ok(HashMap::from_iter([
                (CRAWL_WETH, CRAWL_TOKEN_A),
                (CRAWL_USDC, CRAWL_TOKEN_B),
            ]))
        }
        fn native_sentinel_ids(&self) -> Result<Vec<u64>, CrawlDiscoveryError> {
            Ok(Vec::new())
        }
        fn candidate_graph(
            &self,
            _kinds: &[PoolKind],
        ) -> Result<crate::arb_engine::crawl::discovery::DiscoveryGraph, CrawlDiscoveryError>
        {
            Ok(crate::arb_engine::crawl::discovery::DiscoveryGraph {
                candidates: HashSet::from_iter([CRAWL_TOKEN_A, CRAWL_TOKEN_B]),
                data: self.data.clone(),
            })
        }
    }

    fn crawl_graph() -> PathGraphData {
        let mut data = PathGraphData::default();
        for slot in 1..=2 {
            let graph_id = CRAWL_V4_OFFSET + slot;
            data.edges
                .push((CRAWL_TOKEN_A, CRAWL_TOKEN_B, graph_id, PoolKind::V4));
            data.v4_lookups
                .insert(graph_id, (CRAWL_V4_PM, format!("0x{}", "ab".repeat(32))));
        }
        data
    }

    fn crawl_config_for_test() -> CrawlConfig {
        CrawlConfig {
            chain_id: 1,
            database_path: std::path::PathBuf::from("/nonexistent/stop-edge.sqlite"),
            route: ConstructionRoute::generic_only(),
            pool_kinds: vec![PoolKind::V4],
            pool_type_per_depth: None,
            start_tokens: vec![degenbot_substrate::session_registry::TokenIdentity::erc20(
                CRAWL_WETH,
            )],
            end_tokens: vec![degenbot_substrate::session_registry::TokenIdentity::erc20(
                CRAWL_WETH,
            )],
            min_depth: 2,
            max_depth: Some(2),
            discovery_batch_size: 1,
            intake_window: 1,
            path_cap: None,
            retry: RetryPolicy {
                max_attempts: 1,
                base_delay: 0.0,
                max_delay: 0.0,
                jitter: 0.0,
            },
            policy: CrawlPathPolicy::default(),
            oracle: None,
            policy_batch_size: 1,
            profit_token: CRAWL_USDC,
            snapshot_block: None,
            state_block: Some(CRAWL_BLOCK),
        }
    }

    /// A seat whose unit stays in flight until the crawl's own teardown latches,
    /// recording the crawl's pose and join fact at that moment — the window a
    /// latched stop has to leave draining, observed from inside the crawl.
    struct DriftingSeat {
        controller: Arc<std::sync::OnceLock<Arc<CrawlController>>>,
        observed: Arc<Mutex<Option<(CrawlState, bool)>>>,
        inflight: Arc<Notify>,
    }

    impl CrawlUnitSeat for DriftingSeat {
        fn dispatch(&self, future: CrawlUnitFuture) -> Result<(), String> {
            let holder = Arc::clone(&self.controller);
            let observed = Arc::clone(&self.observed);
            tokio::spawn(async move {
                if let Some(controller) = holder.get() {
                    controller.wait_stop_latched().await;
                    *observed.lock() = Some((controller.state(), controller.is_finished()));
                }
                future.await;
            });
            self.inflight.notify_one();
            Ok(())
        }
    }

    struct CrawlFixture {
        controller: Arc<CrawlController>,
        run: tokio::task::JoinHandle<()>,
        observed: Arc<Mutex<Option<(CrawlState, bool)>>>,
    }

    fn live_crawl_for_test(driver: &Arc<EngineDriver>) -> CrawlFixture {
        let observed = Arc::new(Mutex::new(None));
        let holder = Arc::new(std::sync::OnceLock::new());
        let inflight = Arc::new(Notify::new());
        let seat = Arc::new(DriftingSeat {
            controller: Arc::clone(&holder),
            observed: Arc::clone(&observed),
            inflight: Arc::clone(&inflight),
        });
        let io = Arc::new(ConstructionIo::new(Arc::new(NoDb), Arc::new(UnreachedRpc)));
        let config = crawl_config_for_test();
        let admission = Arc::new(RegistrationAdmission::new(
            Arc::clone(driver.bot()),
            io,
            Arc::clone(driver.stages()),
            Arc::clone(driver.verify()),
            driver.verify().ledger(),
            Arc::new(CrawlFlights::new()),
            Arc::new(config.admission_settings()),
        ));
        let host = CrawlHost {
            admission,
            snapshot: None,
        };
        let controller = CrawlController::attach_with(
            host,
            config,
            Arc::new(SkipSource {
                data: crawl_graph(),
            }),
            seat,
        )
        .expect("the fixture configuration is valid");
        assert!(
            holder.set(Arc::clone(&controller)).is_ok(),
            "the seat's controller holder is set once"
        );
        let runner = Arc::clone(&controller);
        let run = runtime().spawn(async move {
            let _ = runner.run().await;
        });
        runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(5), inflight.notified())
                .await
                .expect("the run submits a unit, so a close below always has a window to drain");
        });
        CrawlFixture {
            controller,
            run,
            observed,
        }
    }

    #[test]
    fn a_close_with_no_crawl_plans_an_empty_edge_and_tears_down_within_the_grace_watchdog() {
        let driver = driver_for_test();
        assert!(
            driver.crawl_handle().is_none(),
            "no crawl is installed until the boot wiring installs one"
        );
        let started = std::time::Instant::now();
        let report = runtime().block_on(driver.close());
        assert_close_returned_within_the_grace_watchdog(started);
        assert_eq!(report.crawl, CrawlExit::None);
        assert_eq!(driver.current_phase(), PumpPhase::Stopped);
    }

    /// **The teardown ordering.** The crawl's stop is latched BEFORE the pump
    /// join, so a unit already in flight sees the crawl `Stopping` (draining, not
    /// truncated) while the join is still unresolved, and only the run's own
    /// resolution reaches `Stopped`.
    #[test]
    fn a_close_latches_the_crawl_before_the_pump_join_within_the_grace_watchdog() {
        let driver = Arc::new(driver_for_test());
        let fixture = live_crawl_for_test(&driver);
        assert_eq!(
            fixture.controller.state(),
            CrawlState::Running {
                last_complete: None
            },
            "the fixture's run is live and its window is not yet drained"
        );
        driver
            .attach_crawl_teardown_for_test(&fixture.controller, fixture.run)
            .expect("a live session admits a crawl");

        let started = std::time::Instant::now();
        let report = runtime().block_on(driver.close());
        assert_close_returned_within_the_grace_watchdog(started);
        assert_eq!(report.from, PumpPhase::Detached);
        assert_eq!(report.crawl, CrawlExit::Resolved);
        assert_eq!(driver.current_phase(), PumpPhase::Stopped);
        assert!(
            driver.crawl_handle().is_none(),
            "the teardown took the pair"
        );
        assert_eq!(
            fixture.controller.state(),
            CrawlState::Stopped,
            "the stop latched `Stopping`, and only the run's resolution reached `Stopped`"
        );
        assert!(
            fixture.controller.run_facts().has_ended(),
            "the run's own resolution landed the fact, not the teardown"
        );
        assert!(fixture.controller.receipts_ended());
        assert_eq!(
            *fixture.observed.lock(),
            Some((CrawlState::Stopping, false)),
            "the unit in flight saw the latched stop and the still-unresolved join, so no receipt was truncated"
        );
    }

    #[test]
    fn begin_crawl_refuses_a_bot_without_construction_io() {
        let driver = Arc::new(driver_for_test());
        let error = driver
            .begin_crawl(crawl_config_for_test())
            .err()
            .expect("a driver with no ConstructionIo cannot boot a crawl");
        assert!(
            matches!(
                error,
                CrawlRefusal::Config(CrawlConfigError::MissingConstructionIo)
            ),
            "got {error}"
        );
        assert!(
            driver.crawl_handle().is_none(),
            "a refused boot installs nothing"
        );
    }

    #[test]
    fn begin_crawl_boots_the_run_and_the_driver_holds_its_join() {
        let bot = Arc::new(Bot::new(1));
        bot.set_construction_io(ConstructionIo::new(Arc::new(NoDb), Arc::new(UnreachedRpc)));
        let stages = Arc::new(EngineStages::with_core(bot.state_arc(), bot.active_delta()));
        let driver = Arc::new(EngineDriver::from_stages(Arc::clone(&bot), stages));

        // A crawl over an EMPTY database: the sweep resolves its graph with no
        // boundary rows, so the run finishes on its own — the boot wiring is what
        // this test pins, not discovery.
        // Under `rust/target` (gitignored), so a leaked sidecar can never reach a
        // commit: the SQLite open writes `-wal`/`-shm` siblings.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../target")
            .join(format!(
                "degenbot-crawl-boot-{}-{:?}.sqlite",
                std::process::id(),
                std::thread::current().id()
            ));
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        // Materialize the (empty) database first: the crawl opens it READ-ONLY,
        // and a filesystem that answers EACCES for a read-only open of a missing
        // file would make this test about the filesystem instead of the boot.
        drop(degenbot_db::DegenbotDb::open(&path).expect("an empty crawl database"));
        let mut config = crawl_config_for_test();
        config.database_path = path.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let controller = driver
            .begin_crawl_with(CrawlBoot::new(config).with_receipts(tx))
            .expect("the driver boots the crawl");

        let handle = driver.crawl_handle().expect("the boot installed the edge");
        runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(10), controller.wait_finished())
                .await
                .expect("the run resolves");
        });
        assert!(
            handle.is_finished(),
            "the driver's join reports the run's end"
        );
        // The run left its OWN answer (a stream-owning consumer reads it instead
        // of the join): this crawl is over an empty database, so it resolves with
        // a refusal — from discovery (an absent boundary token) or from the
        // database read, depending on the filesystem's read-only-open behaviour.
        // The BOOT wiring is what this test pins, so the verdict is only required
        // to be recorded and not clean.
        let outcome = controller
            .run_outcome()
            .expect("the run records how it resolved");
        assert!(
            outcome.detail().is_some(),
            "a refusing run names its reason: got {outcome:?}"
        );
        assert!(
            !outcome.is_clean(),
            "a refused discovery is not a clean run"
        );
        assert!(
            runtime().block_on(async { rx.recv().await }).is_none(),
            "the resolution edge ends the receipt stream"
        );

        // A second boot is refused by the SESSION's table (one crawl per
        // session), before any configuration work can run.
        let error = driver
            .begin_crawl(crawl_config_for_test())
            .err()
            .expect("a driver holds one crawl");
        assert!(
            matches!(error, CrawlRefusal::Pose(_)),
            "a second attach must be the table's refusal, got {error}"
        );

        runtime().block_on(driver.close());
        assert!(
            driver.crawl_handle().is_none(),
            "the teardown took the pair"
        );
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    // ── the pump exit doors ───────────────────────────────────────────────

    #[derive(Clone, Default)]
    struct StopLogCapture {
        events: Arc<std::sync::Mutex<Vec<(tracing::Level, String)>>>,
    }

    impl StopLogCapture {
        fn messages(&self, level: tracing::Level) -> Vec<String> {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter(|(recorded, _)| *recorded == level)
                .map(|(_, message)| message.clone())
                .collect()
        }

        fn describes(&self, needle: &str) -> bool {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|(_, message)| message.contains(needle))
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for StopLogCapture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut visitor = degenbot_core::log_capture::MessageVisitor::default();
            event.record(&mut visitor);
            let message = visitor.into_message().unwrap_or_default();
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((*event.metadata().level(), message));
        }
    }

    /// Deadlock guard only — not an ordering assertion: the park arrival is the
    /// signal, and this budget only turns "the loop never arrived" into a named
    /// failure instead of a parked test thread.
    const DEADLOCK_GUARD: std::time::Duration = std::time::Duration::from_secs(10);

    /// Deadlock guard only — not an ordering assertion: a teardown that never
    /// returns would park the test thread, so the grace is the bound that turns
    /// it into a failure. WHAT the exit did is read from the report, never from
    /// how long it took.
    fn assert_close_returned_within_the_grace_watchdog(started: std::time::Instant) {
        let budget = PUMP_STOP_GRACE + std::time::Duration::from_secs(1);
        let elapsed = started.elapsed();
        assert!(
            elapsed < budget,
            "watchdog: close did not return inside {budget:?}; took {elapsed:?}"
        );
    }

    /// A driver whose pump is resumed on a stream that NEVER yields, so the live
    /// loop parks in its select and only the 500 ms `timed_exit_tick` arm can end
    /// it — the exact shape the cooperative path serves. The returned notify
    /// fires on the stream's FIRST poll, which is the loop's own arrival at
    /// that park.
    fn driver_with_parked_pump() -> (EngineDriver, Arc<Notify>) {
        let driver = driver_for_test();
        let (_stream, claim) = driver.claim_consumer().expect("the hand-off").split();
        let reached_park = Arc::new(Notify::new());
        let signal = Arc::clone(&reached_park);
        driver.seed_session_for_test(SessionSeed::Connected {
            pump: driver.local_pump_for_test(),
            first_block: 100,
            stream: futures_util::stream::poll_fn(move |_cx| {
                signal.notify_one();
                std::task::Poll::<Option<WsEvent>>::Pending
            })
            .boxed(),
        });
        runtime()
            .block_on(driver.run(claim))
            .expect("run with a pending subscribe state");
        assert!(driver.current_phase().live_loop_armed());
        (driver, reached_park)
    }

    #[test]
    fn close_exits_cooperatively_without_aborting_a_parked_pump() {
        use tracing_subscriber::layer::SubscriberExt;
        let capture = StopLogCapture::default();
        let subscriber = tracing_subscriber::registry().with(capture.clone());
        tracing::subscriber::with_default(subscriber, || {
            let (driver, reached_park) = driver_with_parked_pump();
            // The loop's arrival at its select IS the precondition: close below
            // always has a loop parked where only its own machinery can reach
            // the flag.
            runtime().block_on(async {
                tokio::time::timeout(DEADLOCK_GUARD, reached_park.notified())
                    .await
                    .expect("the parked pump reaches its select");
            });

            let started = std::time::Instant::now();
            let report = runtime().block_on(driver.close());
            assert_close_returned_within_the_grace_watchdog(started);

            assert_eq!(
                report.pump,
                PumpExit::Cooperative,
                "the parked loop observed the shutdown flag and returned through its own machinery, so the join resolved inside the grace instead of escalating to an abort"
            );
            assert!(!driver.current_phase().live_loop_armed());
            assert_eq!(driver.current_phase(), PumpPhase::Stopped);
            assert!(
                capture.describes("exited cooperatively"),
                "the cooperative exit must be logged; INFO lines were {:?}",
                capture.messages(tracing::Level::INFO)
            );
            assert!(
                !capture.describes("did not exit cooperatively"),
                "the abort escalation must NOT fire for a pump parked at its select"
            );
        });
    }

    #[test]
    fn close_escalates_to_abort_when_the_grace_expires() {
        let driver = driver_for_test();
        let handle = runtime().spawn(std::future::pending::<()>());
        // A task that never polls the shutdown flag — an unconditional park — is
        // the loop the grace cannot reach. The escalation is what joins it.
        driver.seed_session_for_test(SessionSeed::Running(Box::pin(async {})));
        drop(handle);
        let started = std::time::Instant::now();
        let report = runtime().block_on(driver.close());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the teardown must resolve promptly; took {:?}",
            started.elapsed()
        );
        assert_ne!(report.pump, PumpExit::NotArmed);
        assert_eq!(driver.current_phase(), PumpPhase::Stopped);
    }

    // ── the completion broadcast ─────────────────────────────────────────

    /// The pump's own liveness observation is an input to the loop's landing: a
    /// stall that published before the loop's cooperative close IS the session's
    /// end, and a clean landing without one is the pump finishing.
    #[test]
    fn a_stall_landing_beats_the_clean_finish_it_caused() {
        let stalled = driver_for_test();
        let (publisher, facts) = SessionEndFacts::channel();
        publisher.publish(SessionEndCause::StallWatchdogTripped);
        stalled.seed_stall_facts_for_test(facts);
        stalled.seed_session_for_test(SessionSeed::Running(Box::pin(async {})));
        assert_eq!(
            runtime().block_on(stalled.wait_session_end()),
            SessionEnd::Ended(SessionEndCause::StallWatchdogTripped)
        );

        let clean = driver_for_test();
        clean.seed_session_for_test(SessionSeed::Running(Box::pin(async {})));
        assert_eq!(
            runtime().block_on(clean.wait_session_end()),
            SessionEnd::Ended(SessionEndCause::PumpFinished),
            "a loop that ends on its own reports the plain pump-finished end"
        );
    }

    /// The owner's stop writes the end fact BEFORE the pump join, so the loop's
    /// own landing — even a stall it published while unwinding — is a losing
    /// observation, not a second end.
    #[test]
    fn an_intended_stop_outranks_the_landing_that_follows_it() {
        let driver = Arc::new(driver_for_test());
        let (publisher, facts) = SessionEndFacts::channel();
        driver.seed_stall_facts_for_test(facts);
        let (release, parked) = tokio::sync::oneshot::channel::<()>();
        driver.seed_session_for_test(SessionSeed::Running(Box::pin(async move {
            let _ = parked.await;
        })));

        runtime().block_on(async {
            let closing = tokio::spawn({
                let driver = Arc::clone(&driver);
                async move { driver.close().await }
            });
            // The teardown entry lands as `Stopping`, and its end fact is written
            // before it joins the pump.
            while driver.current_phase() != PumpPhase::Stopping {
                tokio::task::yield_now().await;
            }
            publisher.publish(SessionEndCause::StallWatchdogTripped);
            release.send(()).expect("release the parked loop");
            assert_eq!(
                closing.await.expect("the teardown task").pump,
                PumpExit::Cooperative
            );
        });

        assert_eq!(
            driver.session_end(),
            SessionEnd::Ended(SessionEndCause::IntendedStop),
            "the owner's stop is the end; the loop's stall landing lost the race"
        );
    }

    /// A loop that panics never lands a return, so its end fact is the loud
    /// abort — never the clean pump finish.
    #[test]
    fn a_panicking_loop_lands_the_aborted_end_fact() {
        let driver = driver_for_test();
        driver.seed_session_for_test(SessionSeed::Running(Box::pin(async {
            panic!("simulated pump panic");
        })));
        assert_eq!(
            runtime().block_on(driver.wait_session_end()),
            SessionEnd::Ended(SessionEndCause::Aborted)
        );
    }

    #[test]
    fn wait_pump_finished_resolves_after_the_armed_pump_ends() {
        let driver = driver_for_test();
        // The loop owns the completion sender; its return closes the channel,
        // which IS the terminal completion.
        driver.seed_session_for_test(SessionSeed::Running(Box::pin(async {})));
        runtime().block_on(driver.wait_pump_finished());
    }

    #[test]
    fn wait_pump_finished_resolves_once_when_the_armed_pump_panics() {
        let driver = driver_for_test();
        driver.seed_session_for_test(SessionSeed::Running(Box::pin(async {
            panic!("simulated pump panic");
        })));
        // Two awaits both resolve: a panic is one terminal completion that every
        // waiter observes — it must never leave a waiter hanging.
        runtime().block_on(async {
            driver.wait_pump_finished().await;
            driver.wait_pump_finished().await;
        });
    }

    #[test]
    fn wait_pump_finished_stays_pending_until_the_armed_pump_ends() {
        let driver = driver_for_test();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        driver.seed_session_for_test(SessionSeed::Running(Box::pin(async move {
            let _ = release_rx.await;
        })));
        runtime().block_on(async {
            let mut wait = Box::pin(driver.wait_pump_finished());
            let waker = futures_util::task::noop_waker();
            let mut context = std::task::Context::from_waker(&waker);
            assert!(
                std::future::Future::poll(wait.as_mut(), &mut context).is_pending(),
                "the completion future must stay pending until the pump ends"
            );
            release_tx.send(()).expect("release the pump");
            wait.await;
        });
    }

    #[test]
    fn wait_pump_finished_resolves_for_a_late_waiter() {
        let driver = driver_for_test();
        // A pump that ended before any consumer existed: the sender is gone, so
        // the channel is closed, which IS terminal completion.
        drop(driver.session.take_completion());
        runtime().block_on(driver.wait_pump_finished());
    }

    #[test]
    fn wait_session_end_delivers_the_pump_finished_fact() {
        let driver = driver_for_test();
        driver.seed_session_for_test(SessionSeed::Running(Box::pin(async {})));
        assert_eq!(
            runtime().block_on(driver.wait_session_end()),
            SessionEnd::Ended(SessionEndCause::PumpFinished)
        );
    }

    /// The join-error exit fact (the live loop panicked or was cancelled) is
    /// logged loudly, never an empty arm in the teardown match.
    #[test]
    fn a_pump_join_error_exit_is_logged_loudly() {
        #[derive(Clone, Default)]
        struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().expect("buffer").extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buffer = Buf::default();
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || log_pump_exit(PumpExit::JoinError));
        let text = String::from_utf8(buffer.0.lock().expect("buffer").clone()).expect("utf8");
        assert!(
            text.contains("join error") && text.contains("panicked"),
            "the join-error exit must be logged loudly: {text}"
        );
    }
}
