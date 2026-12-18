//! The session consumer — the ONE consume loop over the session's ordered
//! event stream, and the only place a batch becomes executor work (ADR-093
//! D5/D6).
//!
//! Both first-class consumers drive this module and nothing of their own:
//!
//! - the pure-Rust settlement bot attaches the driver's hand-off and spawns
//!   [`SessionConsumer::run`];
//! - the `PyO3` cockpit builds the same consumer over the same hand-off, and
//!   its Python side keeps only the calling-convention adaptation and the
//!   render drains.
//!
//! # The loop
//!
//! ```text
//! SessionEvent::Block(N)  →  the session's block clock (the ONE clock)
//! SessionEvent::Batch(b)  →  BatchWork (rows + payloads) → BatchExecutor
//!                         →  Batch outcome records (pulled by the adapter)
//! ```
//!
//! The clock comes from the stream's `Block` arm — the same producer call that
//! publishes the header edge — so a batch never advances the clock and a
//! block's view is never published after that block's batches.
//!
//! # The duties the loop owns (and the adapters do not)
//!
//! - **the block clock**: the dispatcher's block time + current block advance
//!   here, exactly once per accepted header, and the advisory fee-history
//!   sample rides the same edge;
//! - **stall detection's feed**: one heartbeat beat per RECEIVED stream event,
//!   so the core stall watchdog observes real stream activity (a silent source
//!   feeds nothing and trips it);
//! - **the loud-abort rule**: a stored leaf failure is re-raised in this
//!   caller's frame BEFORE the next batch is enqueued;
//! - **teardown**: [`SessionConsumer::run`] always closes the session, whether
//!   the loop ended, aborted, or never started.
//!
//! Rendering is deliberately absent: the loop publishes the executor's typed
//! records, and an adapter pulls them (a display fold, a liveness beat, or
//! nothing at all).

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use degenbot_arbitrage::{BlockPriorityFees, CapturedSwap, RevertingFrame};
use degenbot_bot::arb_engine::AccessListRow;
use degenbot_bot::arb_engine::{
    BlockNotification, ConsumerClaim, EngineDriver, EventHandoff, Heartbeat, ResultBatch,
    SessionEvent, SessionStream, SimulatedPathResult, TeardownReport,
};
use degenbot_bot::arb_engine::{
    CapturedSwapRow, CapturedSwapScalars, CapturedSwapState, InlineRevertingFrame,
    InlineSimFailure, InlineSwapFamily,
};
use degenbot_core::eip_1559::{next_base_fee, BaseFeeParams};
use degenbot_pools::solve::SolvePathResult;
use degenbot_rpc::provider::AlloyProvider;
use degenbot_simulation::sim::capture::{PostSwapScalars, PostSwapState, SwapFamily};
use degenbot_submission::{fetch_fee_history, Dispatcher, EnqueueDecline, EnqueueOutcome};
use tokio::sync::mpsc;

use crate::executor::{BatchExecutor, BatchWork};
use crate::row::{PayloadFailure, PayloadRow, RawResult};

/// The session block clock: the ONE clock a batch is consumed at.
///
/// `Block(N)` is the only writer (the stream's ordering guarantee), so the
/// value a batch is enqueued with is the session's current view — never the
/// batch's own `solve_block`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockClock {
    /// The latest accepted block number.
    pub current_block: u64,
    /// The latest accepted block timestamp (the EVM `block.timestamp`).
    pub block_timestamp: u64,
    /// The EIP-1559 base fee of the NEXT block.
    pub base_fee_next: u128,
}

impl BlockClock {
    /// Advance the clock from one accepted header.
    ///
    /// Returns whether the clock moved: a repeated or older header is not
    /// accepted (a rewind would re-consume an epoch's view), and neither is a
    /// header whose next base fee is uncomputable (a gas target of zero for a
    /// block that used gas) — the clock stays at the last block it could price.
    pub fn advance(&mut self, notification: &BlockNotification) -> bool {
        // Strict-monotone acceptance: an equal-number header is the same
        // epoch delivered twice, and accepting it would double-count the
        // epoch, rewrite the dispatcher's block time, and spawn a second
        // advisory fee-history sample. An older header cannot rewind the
        // clock either.
        if notification.number <= self.current_block {
            return false;
        }
        let Ok(base_fee_next) = next_base_fee(
            // fact-fallback: a pre-London header carries no base fee, and next_base_fee still refuses
            u128::from(notification.base_fee_per_gas.unwrap_or(0)),
            u128::from(notification.gas_used),
            u128::from(notification.gas_limit),
            BaseFeeParams::DEFAULT,
        ) else {
            return false;
        };
        self.current_block = notification.number;
        self.block_timestamp = notification.timestamp;
        self.base_fee_next = base_fee_next;
        true
    }

    /// Whether a batch solved for `solve_block` arrived after the clock moved
    /// past it.
    ///
    /// A stale batch is still consumed — at the clock's current block — because
    /// the per-candidate staleness gate (the solve snapshot's state nonces) is
    /// what decides a candidate's fate; the batch count is reported so a lagging
    /// solve is visible instead of silently folded into the current block.
    #[must_use]
    pub const fn is_stale(&self, solve_block: u64) -> bool {
        solve_block < self.current_block
    }
}

/// The lock-free progress view of the consume loop, read by a run loop's
/// heartbeat task (and by a cockpit's diagnostics) without blocking or locking.
#[derive(Clone, Debug, Default)]
pub struct SessionProgress {
    batches: Arc<std::sync::atomic::AtomicU64>,
    blocks: Arc<std::sync::atomic::AtomicU64>,
    current_block: Arc<std::sync::atomic::AtomicU64>,
}

impl SessionProgress {
    /// A fresh, zeroed progress view.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one consumed batch.
    ///
    /// A batch is not a block: streaming delivery fans one block out into many
    /// batches, so the batch count and the block clock stay separate. The
    /// block clock is advanced only by [`Self::note_block`] from an accepted
    /// header.
    pub fn note_batch(&self) {
        self.batches
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Record one accepted header.
    pub fn note_block(&self, block: u64) {
        let previous = self
            .current_block
            .swap(block, std::sync::atomic::Ordering::Relaxed);
        if block != previous {
            self.blocks
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Batches consumed so far.
    #[must_use]
    pub fn batches(&self) -> u64 {
        self.batches.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Distinct block numbers the clock has advanced through.
    #[must_use]
    pub fn blocks(&self) -> u64 {
        self.blocks.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The clock's current block (0 before the first header).
    #[must_use]
    pub fn current_block(&self) -> u64 {
        self.current_block
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// The advisory fee-history policy: every accepted header spawns one
/// percentiles sample into the dispatcher's ring.
///
/// A failed sample is advisory (the previous samples stay valid), exactly as
/// the driver-side leaf always behaved — a fee observation never fails a
/// session.
pub struct FeeHistoryPolicy {
    /// The provider the sample is read through.
    pub provider: Arc<AlloyProvider>,
    /// How many blocks the sample covers.
    pub block_count: u64,
    /// The reward percentiles (`eth_feeHistory`'s second argument).
    pub percentiles: Vec<f64>,
}

/// The session's clock handles: the coordination state the loop drives and the
/// optional fee-history sample.
pub struct SessionClock {
    /// The session's one dispatcher (block time, current block, the fee ring).
    pub dispatcher: Arc<Mutex<Dispatcher>>,
    /// The cross-block path-suppression registry.
    ///
    /// It is a separate policy value from the dispatcher (the sim seam locks it
    /// directly), and a batch's `removed` set is the engine telling the session
    /// those paths are gone: their suppression entries would otherwise outlive
    /// the path ids and suppress a later path that reuses one.
    pub suppression: Option<Arc<Mutex<degenbot_submission::PathSuppression>>>,
    /// The advisory fee-history sample, when this session records one.
    pub fee_history: Option<FeeHistoryPolicy>,
}

impl SessionClock {
    /// A clock over the session's dispatcher, recording no fee history.
    #[must_use]
    pub fn new(dispatcher: Arc<Mutex<Dispatcher>>) -> Self {
        Self {
            dispatcher,
            suppression: None,
            fee_history: None,
        }
    }

    /// Discard a removed path's cross-block suppression entry.
    #[must_use]
    pub fn with_suppression(
        mut self,
        suppression: Arc<Mutex<degenbot_submission::PathSuppression>>,
    ) -> Self {
        self.suppression = Some(suppression);
        self
    }

    /// Record the advisory fee-history sample per accepted header.
    #[must_use]
    pub fn with_fee_history(mut self, fee_history: FeeHistoryPolicy) -> Self {
        self.fee_history = Some(fee_history);
        self
    }
}

/// The consumer's session-scoped policy values.
pub struct ConsumerPolicy {
    /// Whether a natural stream end is the intended teardown.
    ///
    /// `true` for a session whose own stop closes the stream (the driver's
    /// `close`); `false` for a supervised session, where a stream end means the
    /// pump died outside a teardown and the end verdict says so loudly.
    pub allow_quiet_end: bool,
    /// The heartbeat the stall watchdog observes. Beat once per RECEIVED stream
    /// event.
    pub heartbeat: Option<Heartbeat>,
    /// The shared progress view a run loop reads.
    pub progress: SessionProgress,
}

impl ConsumerPolicy {
    /// A policy over a fresh progress view, with no heartbeat attached.
    #[must_use]
    pub fn new(allow_quiet_end: bool) -> Self {
        Self {
            allow_quiet_end,
            heartbeat: None,
            progress: SessionProgress::new(),
        }
    }
}

/// How a session's ordered stream ended.
///
/// The core Session-end ranking never names this type: THIS crate (the upper
/// one) owns the translation into the core's consumer-outcome vocabulary (the
/// `From` impls below), so both drivers exchange the core's stable spelling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsumerEnd {
    /// A natural stream end that this session's teardown intended.
    QuietEnd,
    /// A natural stream end this session did NOT intend — the pump stopped.
    PumpStopped,
}

impl ConsumerEnd {
    /// The stable spelling both driver shells exchange.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::QuietEnd => "quiet-end",
            Self::PumpStopped => "pump-stopped",
        }
    }
}

/// The ONE translation of [`ConsumerEnd`] into the core's Session-end ranking
/// vocabulary (`degenbot_bot::arb_engine::ConsumerOutcome`) — the vocabulary
/// `rank` folds.
///
/// The core module never names [`ConsumerEnd`]; the translation lives here, on
/// the upper crate's own type.
impl From<ConsumerEnd> for degenbot_bot::arb_engine::ConsumerOutcome {
    fn from(end: ConsumerEnd) -> Self {
        match end {
            ConsumerEnd::QuietEnd => Self::QuietEnd,
            ConsumerEnd::PumpStopped => Self::PumpStopped,
        }
    }
}

/// The translation of a consume-loop report into the core's consumer-outcome
/// vocabulary: the report's own end verdict, or `ConsumerOutcome::Failed` for
/// a report whose loop aborted before the stream closed.
impl From<&ConsumerReport> for degenbot_bot::arb_engine::ConsumerOutcome {
    fn from(report: &ConsumerReport) -> Self {
        report.end.map_or(Self::Failed, Self::from)
    }
}

/// The consume loop's product: how many batches ran and how the stream ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConsumerReport {
    /// Batches enqueued in arrival order.
    pub batches: u64,
    /// Distinct header ticks the clock advanced through.
    pub blocks: u64,
    /// Batches whose `solve_block` was behind the clock when they arrived.
    pub stale_batches: u64,
    /// Natural end-of-stream observations (always 1 once the stream closed).
    pub end_of_stream: u64,
    /// The terminal verdict; `None` when the loop aborted before the stream
    /// closed (the abort's own detail rides [`ConsumerError`]).
    pub end: Option<ConsumerEnd>,
}

/// Which class of fact a [`ConsumerError`] reports.
///
/// The core is the ONE stamping site: a refusal kind is set by the constructor
/// that raises the refusal, and [`ConsumerErrorKind::LeafFailure`] only where
/// the consume loop surfaces a pipeline leaf failure. A shell never stamps a
/// kind — it reads the one the core recorded — so a refusal cannot be reported
/// as a leaf failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsumerErrorKind {
    /// The move found no attached session: the consumer was never handed the
    /// engine's one event hand-off.
    NoSession,
    /// The move found the claim already used: `resume` is a session's one
    /// start, and a spent claim starts nothing.
    ClaimSpent,
    /// The move found a session already attached: `attach` installs one
    /// session, and a second attach refuses replacement (the refusal hands the
    /// un-installed hand-off and driver back).
    AlreadyAttached,
    /// The session's driver refused the move; `detail` is the driver's own
    /// refusal text.
    DriverRefusedTheMove,
    /// A pipeline leaf ran and failed; `detail` is the leaf's own text.
    LeafFailure,
}

/// A consumer-loop abort: the leaf failure that stopped the loop, or the
/// refusal that ended the move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsumerError {
    /// Which class of fact this abort reports — a refusal (no leaf ran) or a
    /// leaf failure. The classifier a shell maps by.
    pub kind: ConsumerErrorKind,
    /// The batch index whose pass the failure belongs to (the batch count at
    /// the moment the failure surfaced).
    pub batch_index: u64,
    /// The failure's or refusal's own detail (never paraphrased).
    pub detail: String,
    /// The counts the loop reached before it stopped.
    pub report: ConsumerReport,
}

/// The session-attached consumer's product: the loop's report plus the ONE
/// shared teardown.
#[derive(Debug)]
pub struct SessionReport {
    /// The consume loop's report.
    pub consumer: ConsumerReport,
    /// The session's teardown report (the same value every close caller gets).
    pub teardown: TeardownReport,
}

/// A second attach's refusal: the typed error plus EVERY value the refused
/// move did not install.
///
/// The hand-off travels back un-split and the driver with it, so the refusal
/// consumes nothing by construction — the caller may attach the pair to
/// another consumer.
pub struct AttachRefusal {
    /// The refusal's own typed error ([`ConsumerErrorKind::AlreadyAttached`]),
    /// stamped at the core's `already_attached` constructor.
    pub error: ConsumerError,
    /// The hand-off the refused move did not install.
    pub handoff: EventHandoff,
    /// The driver the refused move did not install.
    pub driver: Arc<EngineDriver>,
}

impl std::fmt::Debug for AttachRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttachRefusal")
            .field("error", &self.error)
            .field("handoff", &self.handoff)
            .finish_non_exhaustive()
    }
}

/// A transactional attach's failure: the typed error of the stage that failed
/// — admission or acquisition — plus the driver the failed move did not
/// install.
///
/// The stages fail DISTINCTLY: the admission refusal ([`Self::Refused`]) is the
/// core's own `AlreadyAttached` stamp and never invokes the acquisition
/// closure (handed back UN-invoked, so the hand-off source is untouched), while
/// an acquisition failure ([`Self::Acquisition`]) carries the caller's own
/// error through untouched — the core classifies only what it raises itself.
/// Neither arm installs anything, and both hand the driver back.
pub enum AttachFailure<E, A> {
    /// Admission refused the attach BEFORE the acquisition ran.
    Refused {
        /// The refusal's own typed error
        /// ([`ConsumerErrorKind::AlreadyAttached`]), stamped at the core's
        /// `already_attached` constructor.
        error: ConsumerError,
        /// The driver the refused move did not install.
        driver: Arc<EngineDriver>,
        /// The acquisition closure, handed back UN-invoked.
        acquire: A,
    },
    /// The acquisition ran and failed: nothing was installed.
    Acquisition {
        /// The caller's own acquisition error, passed through untouched.
        error: E,
        /// The driver the failed move did not install.
        driver: Arc<EngineDriver>,
    },
}

impl<E, A> std::fmt::Debug for AttachFailure<E, A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { error, .. } => f
                .debug_struct("AttachFailure::Refused")
                .field("error", error)
                .finish_non_exhaustive(),
            Self::Acquisition { .. } => f
                .debug_struct("AttachFailure::Acquisition")
                .finish_non_exhaustive(),
        }
    }
}

/// A session-attached consumer's failure: the loop's abort (or the session's
/// own refusal) plus the teardown that always followed it.
#[derive(Debug)]
pub struct SessionFailure {
    /// The abort.
    pub error: ConsumerError,
    /// The teardown the failure path still ran (`None` only when no session was
    /// ever attached, so there was nothing to close).
    pub teardown: Option<TeardownReport>,
}

/// Where the consumer reads its ordered events from — the input side of the
/// session, distinct from the bot's producer that writes into it.
///
/// The production source is the driver's [`SessionStream`]; a scripted source is
/// an `mpsc` receiver, which is how the shared event-sequence oracle and the
/// `PyO3` seam drive the same consumer without a live pump.
pub trait EventFeed: Send {
    /// Await the next event; `None` is the stream's natural end.
    fn recv(&mut self) -> Pin<Box<dyn Future<Output = Option<SessionEvent>> + Send + '_>>;
}

impl EventFeed for SessionStream {
    fn recv(&mut self) -> Pin<Box<dyn Future<Output = Option<SessionEvent>> + Send + '_>> {
        Box::pin(SessionStream::recv(self))
    }
}

impl EventFeed for mpsc::UnboundedReceiver<SessionEvent> {
    fn recv(&mut self) -> Pin<Box<dyn Future<Output = Option<SessionEvent>> + Send + '_>> {
        Box::pin(mpsc::UnboundedReceiver::recv(self))
    }
}

/// The session half the consumer drives: the ordered stream, the one claim, and
/// the driver whose lifecycle the consumer owns end to end.
struct SessionHalf {
    stream: SessionStream,
    claim: Option<ConsumerClaim>,
    driver: Arc<EngineDriver>,
}

/// The session consumer: the consume loop plus the session it consumes.
pub struct SessionConsumer {
    executor: Arc<BatchExecutor>,
    clock_handles: SessionClock,
    policy: ConsumerPolicy,
    clock: BlockClock,
    session: Option<SessionHalf>,
}

impl SessionConsumer {
    /// Build the consumer over one executor and one session clock.
    #[must_use]
    pub fn new(executor: Arc<BatchExecutor>, clock: SessionClock, policy: ConsumerPolicy) -> Self {
        Self {
            executor,
            clock_handles: clock,
            policy,
            clock: BlockClock::default(),
            session: None,
        }
    }

    /// Attach the session's one hand-off and its driver — the non-consuming
    /// form, for a caller that already holds the hand-off.
    ///
    /// The hand-off's claim is moved into [`Self::resume`], so production cannot
    /// start without the attached-consumer proof the claim carries. One session
    /// at a time: while a session is attached, a second attach refuses
    /// replacement and hands its un-installed values back (consumes nothing).
    ///
    /// # Errors
    ///
    /// [`AttachRefusal`] ([`ConsumerErrorKind::AlreadyAttached`]) when a session
    /// is already attached. A caller that must TAKE a hand-off from somewhere
    /// else uses [`Self::attach_with`], which orders admission before the
    /// taking.
    pub fn attach(
        &mut self,
        handoff: EventHandoff,
        driver: Arc<EngineDriver>,
    ) -> Result<(), AttachRefusal> {
        // The direct form's hand-off is already in hand, so its acquisition is
        // the trivial one; a refusal hands that acquisition back UN-invoked and
        // this arm reclaims the hand-off from it — the refusal still returns
        // the un-installed values and consumes nothing.
        let acquire = || Ok::<_, std::convert::Infallible>(handoff);
        match self.attach_inner(driver, acquire) {
            Ok(()) => Ok(()),
            Err(AttachFailure::Refused {
                error,
                driver,
                acquire,
            }) => {
                let handoff = match acquire() {
                    Ok(handoff) => handoff,
                    Err(never) => match never {},
                };
                Err(AttachRefusal {
                    error,
                    handoff,
                    driver,
                })
            }
            Err(AttachFailure::Acquisition { error, .. }) => match error {},
        }
    }

    /// Attach the session's one hand-off, acquired on demand — the
    /// transactional form.
    ///
    /// Admission runs FIRST: `acquire` is invoked only when attachment can
    /// proceed, so a refused attach never reaches the hand-off source — an
    /// engine's hand-off stays claimable where it was. After acquisition,
    /// installation cannot be refused: [`Self::attach_inner`] installs the
    /// admitted pair unconditionally, and `&mut self` is held across `acquire`,
    /// so the admission rule cannot change under the move.
    ///
    /// # Errors
    ///
    /// [`AttachFailure::Refused`] ([`ConsumerErrorKind::AlreadyAttached`]) when
    /// a session is already attached — `acquire` is handed back UN-invoked — or
    /// [`AttachFailure::Acquisition`] when `acquire` failed, its own error
    /// passed through untouched and nothing installed. Both arms hand the
    /// driver back.
    pub fn attach_with<E, A>(
        &mut self,
        driver: Arc<EngineDriver>,
        acquire: A,
    ) -> Result<(), AttachFailure<E, A>>
    where
        A: FnOnce() -> Result<EventHandoff, E>,
    {
        self.attach_inner(driver, acquire)
    }

    /// The ONE admission + install implementation every attach form shares.
    ///
    /// Admission runs before the acquisition closure, and the closure runs
    /// before installation — so the admission rule never refuses an
    /// installation that already took a hand-off, and a refused attach never
    /// touches the hand-off source.
    fn attach_inner<E, A>(
        &mut self,
        driver: Arc<EngineDriver>,
        acquire: A,
    ) -> Result<(), AttachFailure<E, A>>
    where
        A: FnOnce() -> Result<EventHandoff, E>,
    {
        if !self.attach_admissible() {
            return Err(AttachFailure::Refused {
                error: already_attached(),
                driver,
                acquire,
            });
        }
        let handoff = acquire().map_err(|error| AttachFailure::Acquisition {
            error,
            driver: Arc::clone(&driver),
        })?;
        let (stream, claim) = handoff.split();
        self.session = Some(SessionHalf {
            stream,
            claim: Some(claim),
            driver,
        });
        Ok(())
    }

    /// Whether an attach would admit a hand-off — the ONE attach legality rule
    /// every attach form shares, checked by [`Self::attach_inner`] before the
    /// hand-off is acquired.
    ///
    /// `true` while no session is attached (including after [`Self::run`]
    /// consumed one — attach-after-run is admitted); `false` while a session is
    /// attached, where a second attach would replace it. Private: a caller
    /// that must not take a hand-off before admission uses
    /// [`Self::attach_with`], which orders the check itself.
    fn attach_admissible(&self) -> bool {
        self.session.is_none()
    }

    /// The clock as the loop last accepted it.
    #[must_use]
    pub fn clock(&self) -> BlockClock {
        self.clock
    }

    /// The shared progress view (the loop's own handle).
    #[must_use]
    pub fn progress(&self) -> SessionProgress {
        self.policy.progress.clone()
    }

    /// Start production: the claim's one use is the driver's `run`.
    ///
    /// A refusal closes the session before returning: a consumer that could not
    /// start must not leave a session running with nobody consuming it.
    ///
    /// # Errors
    ///
    /// [`SessionFailure`] when no session is attached
    /// ([`ConsumerErrorKind::NoSession`]), the claim was already used
    /// ([`ConsumerErrorKind::ClaimSpent`]), or the driver refused the move
    /// ([`ConsumerErrorKind::DriverRefusedTheMove`], the refusal's own text
    /// kept). Each refusal is stamped with its own kind at its constructor.
    pub async fn resume(&mut self) -> Result<(), SessionFailure> {
        let Some(half) = self.session.as_mut() else {
            return Err(unattached("resume"));
        };
        let Some(claim) = half.claim.take() else {
            return Err(claim_spent("resume"));
        };
        match half.driver.run(claim).await {
            Ok(()) => Ok(()),
            Err(error) => {
                let teardown = half.driver.close().await;
                Err(SessionFailure {
                    error: ConsumerError {
                        kind: ConsumerErrorKind::DriverRefusedTheMove,
                        batch_index: 0,
                        detail: error.to_string(),
                        report: ConsumerReport::default(),
                    },
                    teardown: Some(teardown),
                })
            }
        }
    }

    /// Consume the attached session's stream, then close the session.
    ///
    /// Close runs on EVERY path — a clean `quiet-end`, a loud abort, and a
    /// stream that had already closed before the loop started — so no consumer
    /// exit leaves a session running.
    ///
    /// # Errors
    ///
    /// [`SessionFailure`] when the loop aborted; the teardown is still reported.
    pub async fn run(&mut self) -> Result<SessionReport, SessionFailure> {
        let Some(half) = self.session.take() else {
            return Err(unattached("run"));
        };
        // The claim's work is the attachment proof: `resume` already consumed
        // it, so the pattern drops it here without a `drop` call.
        let SessionHalf {
            mut stream,
            claim: _,
            driver,
        } = half;
        let outcome = self.consume(&mut stream).await;
        let teardown = driver.close().await;
        match outcome {
            Ok(consumer) => Ok(SessionReport { consumer, teardown }),
            Err(error) => Err(SessionFailure {
                error,
                teardown: Some(teardown),
            }),
        }
    }

    /// The consume loop over one event source.
    ///
    /// # Errors
    ///
    /// [`ConsumerError`] when the ordered lane stored a leaf failure
    /// ([`ConsumerErrorKind::LeafFailure`]): the detail is re-raised HERE, in the
    /// caller's frame, before any further batch is enqueued.
    pub async fn consume(
        &mut self,
        source: &mut dyn EventFeed,
    ) -> Result<ConsumerReport, ConsumerError> {
        let mut report = ConsumerReport::default();
        loop {
            let Some(event) = source.recv().await else {
                report.end_of_stream = 1;
                report.end = Some(if self.policy.allow_quiet_end {
                    ConsumerEnd::QuietEnd
                } else {
                    ConsumerEnd::PumpStopped
                });
                // Nothing else can enqueue, so quiescing the lane is what makes
                // the terminal verdict truthful: a leaf failure still in flight
                // is surfaced here rather than after the report said the stream
                // ran clean, and the record stream's tail is published for the
                // adapter's drain (which then observes its own end).
                return match self.quiesce().await {
                    Ok(()) => Ok(report),
                    Err(failure) => Err(ConsumerError {
                        kind: ConsumerErrorKind::LeafFailure,
                        batch_index: report.batches,
                        detail: failure.detail,
                        report,
                    }),
                };
            };
            // One beat per RECEIVED event: the stall watchdog observes actual
            // stream activity, never a timer of this loop's own.
            if let Some(heartbeat) = &self.policy.heartbeat {
                heartbeat.beat();
            }
            // The loud-abort rule's placement: between receipt and handling, so
            // a stored leaf failure stops the loop BEFORE this event's batch
            // reaches the lane. The lane is already stopping on that failure;
            // draining it here publishes what completed and keeps the record
            // stream's end with this loop's end.
            if let Some(error) = self.stored_failure(&report) {
                let _ = self.quiesce().await;
                return Err(error);
            }
            match event {
                SessionEvent::Block(notification) => self.accept_block(&notification, &mut report),
                SessionEvent::Batch(batch) => {
                    if self.enqueue_batch(&batch, &mut report).is_err() {
                        // The lane's typed decline is terminal for this loop:
                        // the refused batch — and every later one — cannot run.
                        // Quiescing publishes the record stream's tail; the
                        // lane's own authoritative failure is this loop's
                        // verdict, and a lane closed WITHOUT one ends the pump
                        // (the source is still feeding, so this loop did not
                        // intend the end).
                        let _ = self.quiesce().await;
                        return if let Some(failure) = self.executor.failure() {
                            Err(ConsumerError {
                                kind: ConsumerErrorKind::LeafFailure,
                                batch_index: report.batches,
                                detail: failure.detail,
                                report,
                            })
                        } else {
                            report.end = Some(ConsumerEnd::PumpStopped);
                            Ok(report)
                        };
                    }
                }
            }
        }
    }

    /// Drain the ordered lane: no further batch can be enqueued, so the lane's
    /// stored failure (if any) is this session's terminal verdict, and the
    /// record stream's tail is published for the adapter's drain.
    ///
    /// The lane's own shutdown is idempotent and total, so a quiesce after a
    /// failed or already-closed lane reports the same verdict instead of
    /// hanging on a second join.
    async fn quiesce(&self) -> Result<(), degenbot_submission::PipelineFailure> {
        self.executor.shutdown().await
    }

    /// Take the lane's stored failure, if any, rendered for this loop's counts.
    fn stored_failure(&self, report: &ConsumerReport) -> Option<ConsumerError> {
        self.executor
            .raise_if_failed()
            .err()
            .map(|failure| ConsumerError {
                kind: ConsumerErrorKind::LeafFailure,
                batch_index: report.batches,
                detail: failure.detail,
                report: *report,
            })
    }

    /// Accept one header: the session's ONE block clock.
    fn accept_block(&mut self, notification: &BlockNotification, report: &mut ConsumerReport) {
        if !self.clock.advance(notification) {
            // A repeated or older header never rewinds the clock (and never
            // re-publishes an epoch's view).
            return;
        }
        report.blocks += 1;
        {
            let mut dispatcher = self
                .clock_handles
                .dispatcher
                .lock()
                // fact-fallback: a poisoned dispatcher lock is recovered; the lock guards no fact of its own
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            dispatcher.record_block_time(notification.number, notification.timestamp);
            dispatcher.advance_block(notification.number);
        }
        if let Some(fee) = &self.clock_handles.fee_history {
            let dispatcher = Arc::clone(&self.clock_handles.dispatcher);
            let provider = Arc::clone(&fee.provider);
            let percentiles = fee.percentiles.clone();
            let block_count = fee.block_count;
            let block = notification.number;
            // Advisory and fire-and-forget: a failed sample leaves the previous
            // ones valid, so the block clock is never parked on an RPC.
            degenbot_core::runtime::get_runtime().spawn(async move {
                let _ = fetch_fee_history(&provider, &dispatcher, block_count, block, &percentiles)
                    .await;
            });
        }
        self.policy.progress.note_block(self.clock.current_block);
    }

    /// Enqueue one batch's work at the session's current clock.
    ///
    /// Returns the lane's typed decline when it refused the batch. A declined
    /// batch never entered the lane — nothing was counted, spawned, or queued —
    /// so the loop, not the lane, decides what the refusal means.
    fn enqueue_batch(
        &mut self,
        batch: &ResultBatch,
        report: &mut ConsumerReport,
    ) -> Result<(), EnqueueDecline> {
        if self.clock.is_stale(batch.solve_block) {
            report.stale_batches += 1;
        }
        // The engine's removals are session facts, not batch work: a removed
        // path's suppression entry is dropped HERE, where the batch is read, so
        // the registry cannot keep suppressing an id the engine retired.
        if let Some(suppression) = &self.clock_handles.suppression {
            if !batch.removed.is_empty() {
                let mut suppression = suppression
                    .lock()
                    // fact-fallback: a poisoned suppression lock is recovered; the lock guards no fact of its own
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for path_id in &batch.removed {
                    suppression.discard_path(*path_id);
                }
            }
        }
        let mut work = batch_work(batch, &self.clock, self.executor.inline_deployment_id());
        work.block_priority_fees = self.priority_fees();
        match self.executor.enqueue(work) {
            EnqueueOutcome::Accepted => {
                report.batches += 1;
                self.policy.progress.note_batch();
                Ok(())
            }
            EnqueueOutcome::Declined(decline) => Err(decline),
        }
    }

    /// The dispatcher's latest recorded priority-fee percentiles, if any.
    fn priority_fees(&self) -> Option<BlockPriorityFees> {
        let dispatcher = self
            .clock_handles
            .dispatcher
            .lock()
            // fact-fallback: a poisoned dispatcher lock is recovered; the lock guards no fact of its own
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        block_priority_fees_from(dispatcher.block_priority_fees())
    }
}

/// The batch work record's priority-fee sample, from the dispatcher's ring.
///
/// Both percentiles or nothing: `p10` and `p50` are two different facts, and a
/// missing p10 published as zero would price the batch's fees off a percentile
/// the window never carried. The ring's newest block is the sample's identity,
/// so a partial window for that block is a state the caller must see as absent.
fn block_priority_fees_from(
    ring: &std::collections::BTreeMap<u64, std::collections::BTreeMap<u64, u128>>,
) -> Option<BlockPriorityFees> {
    let (&block, fees) = ring.last_key_value()?;
    Some(BlockPriorityFees {
        block,
        p10: alloy::primitives::U256::from(*fees.get(&10)?),
        p50: alloy::primitives::U256::from(*fees.get(&50)?),
    })
}

/// A session move the consumer could not make: no session was ever attached.
fn unattached(method: &str) -> SessionFailure {
    SessionFailure {
        error: ConsumerError {
            kind: ConsumerErrorKind::NoSession,
            batch_index: 0,
            detail: format!("the session consumer has no attached session to {method}"),
            report: ConsumerReport::default(),
        },
        teardown: None,
    }
}

/// A session move the consumer could not make: a session is already attached.
///
/// The ONE [`ConsumerErrorKind::AlreadyAttached`] stamping site, raised by the
/// admission check every attach form shares — a shell reads the classification
/// the core recorded (a shell stamps no kind of its own).
fn already_attached() -> ConsumerError {
    ConsumerError {
        kind: ConsumerErrorKind::AlreadyAttached,
        batch_index: 0,
        detail: "the session consumer already has an attached session; a second attach \
                 refuses replacement"
            .to_owned(),
        report: ConsumerReport::default(),
    }
}

/// A session move the consumer could not make: the claim was already used.
///
/// The refusal names the spent claim, not the attachment — a consumer whose
/// claim went to a refused start still holds its session.
fn claim_spent(method: &str) -> SessionFailure {
    SessionFailure {
        error: ConsumerError {
            kind: ConsumerErrorKind::ClaimSpent,
            batch_index: 0,
            detail: format!("the consumer's claim was already used; {method} refused"),
            report: ConsumerReport::default(),
        },
        teardown: None,
    }
}

/// Translate one engine solve row into the executor's raw row.
///
/// The one seam extraction both consumers share: `U256` values saturate into
/// `u128` (the executor's threshold arithmetic is `u128`).
#[must_use]
pub fn raw_row(path_id: u64, result: &SolvePathResult, solve_block: u64) -> RawResult {
    // fact-fallback: a value beyond u128 saturates to the executor's arithmetic ceiling
    let saturate = |value: &alloy::primitives::U256| u128::try_from(*value).unwrap_or(u128::MAX);
    RawResult {
        path_id,
        optimal_input: saturate(&result.optimal_input),
        profit: saturate(&result.profit),
        hop_outputs: result.hop_outputs.iter().map(saturate).collect(),
        consumed_inputs: result.consumed_inputs.iter().map(saturate).collect(),
        solve_block,
        state_nonces: result.state_nonces.clone(),
    }
}

/// Translate one engine inline-sim payload into the executor's payload row.
///
/// A payload row's resolve miss is the assembly stage's loud-abort arm, so this
/// extraction never fabricates a path.
#[must_use]
pub fn payload_row(
    sim: &SimulatedPathResult,
    deployment_id: degenbot_execution::DeploymentId,
) -> PayloadRow {
    PayloadRow {
        candidate_id: degenbot_execution::CandidateId::new(sim.path_id, deployment_id),
        gross_profit: sim.gross_profit,
        net_profit: sim.net_profit,
        gas_used: sim.gas_used,
        priority_fee: sim.priority_fee,
        base_fee_next: sim.base_fee_next,
        execute_calldata: alloy::primitives::Bytes::from(sim.execute_calldata.clone()),
        access_list: sim.access_list.as_deref().map(access_list),
        failure: sim.failure.as_ref().map(|failure| PayloadFailure {
            bucket: failure.bucket.clone(),
            fail_index: failure.fail_index,
            revert_data: alloy::primitives::Bytes::from(failure.revert_data.clone()),
            reverting_frame: failure.reverting_frame.as_ref().map(engine_reverting_frame),
            zero_capital: failure.zero_capital,
            // The capture diagnostics cross with the rest of the record: the
            // inline arm keeps them, so the dump reasons from measurements.
            log_hook_firings: failure.log_hook_firings,
            reverted_swaps: failure
                .reverted_swaps
                .as_ref()
                .map(|swaps| swaps.iter().map(captured_swap).collect()),
            call_trace: failure.call_trace.clone(),
        }),
        // The sim's own capture rides the row: a failed payload's dump then
        // shows the ACTUAL swap amounts beside the request's expected ones.
        captured_swaps: sim.captured_swaps.iter().map(captured_swap).collect(),
    }
}

/// The engine primitive access-list rows back into the RPC access-list shape.
fn access_list(rows: &[AccessListRow]) -> alloy::rpc::types::AccessList {
    alloy::rpc::types::AccessList(
        rows.iter()
            .map(|row| alloy::rpc::types::AccessListItem {
                address: row.address,
                storage_keys: row
                    .storage_keys
                    .iter()
                    .map(|key| alloy::primitives::B256::from(*key))
                    .collect(),
            })
            .collect(),
    )
}

/// The engine's primitive swap mirror back into the sim core's decoded swap.
fn captured_swap(row: &CapturedSwapRow) -> CapturedSwap {
    CapturedSwap {
        emitter: row.emitter,
        family: match row.family {
            InlineSwapFamily::V2 => SwapFamily::V2,
            InlineSwapFamily::V3 => SwapFamily::V3,
            InlineSwapFamily::V4 => SwapFamily::V4,
        },
        amount0: row.amount0,
        amount1: row.amount1,
        state: match row.state {
            CapturedSwapState::AmountsOnly => PostSwapState::AmountsOnly,
            CapturedSwapState::Concentrated(scalars) => {
                PostSwapState::Concentrated(PostSwapScalars {
                    sqrt_price_x96: scalars.sqrt_price_x96,
                    liquidity: scalars.liquidity,
                    tick: scalars.tick,
                })
            }
        },
    }
}

/// Reassemble the engine's inline-sim payload from the executor's payload row —
/// the inverse of [`payload_row`].
///
/// The scripted session door parses a caller's payload dict into a
/// [`PayloadRow`] (the FFI's boundary parser) and needs the engine value back to
/// feed the loop. Both projections therefore live here, next to each other: one
/// field list, pinned inverse by
/// `the_payload_row_and_the_simulated_path_are_inverse`. An adapter that owned
/// only the reverse direction would silently drop a field the forward one
/// carries, so the pair owns both.
///
/// `hop_count` is an argument because the row does not carry it: a candidate's
/// hop count is the resolved path info's, which the executor derives, so the
/// engine value's copy never crosses the seam.
#[must_use]
pub fn simulated_path(row: &PayloadRow, hop_count: usize) -> SimulatedPathResult {
    SimulatedPathResult {
        path_id: row.candidate_id.path_id(),
        gross_profit: row.gross_profit,
        net_profit: row.net_profit,
        gas_used: row.gas_used,
        priority_fee: row.priority_fee,
        base_fee_next: row.base_fee_next,
        execute_calldata: row.execute_calldata.to_vec(),
        access_list: row.access_list.as_ref().map(access_list_rows),
        captured_swaps: row.captured_swaps.iter().map(captured_swap_row).collect(),
        hop_count,
        failure: row.failure.as_ref().map(inline_sim_failure),
    }
}

/// The RPC access-list shape back into the engine's primitive rows — the
/// inverse of [`access_list`].
fn access_list_rows(list: &alloy::rpc::types::AccessList) -> Vec<AccessListRow> {
    list.0
        .iter()
        .map(|item| AccessListRow {
            address: item.address,
            storage_keys: item
                .storage_keys
                .iter()
                .map(|key| alloy::primitives::U256::from_be_bytes(key.0))
                .collect(),
        })
        .collect()
}

/// The sim core's decoded swap back into the engine's primitive mirror — the
/// inverse of [`captured_swap`].
fn captured_swap_row(swap: &CapturedSwap) -> CapturedSwapRow {
    CapturedSwapRow {
        emitter: swap.emitter,
        family: match swap.family {
            SwapFamily::V2 => InlineSwapFamily::V2,
            SwapFamily::V3 => InlineSwapFamily::V3,
            SwapFamily::V4 => InlineSwapFamily::V4,
        },
        amount0: swap.amount0,
        amount1: swap.amount1,
        state: match swap.state {
            PostSwapState::AmountsOnly => CapturedSwapState::AmountsOnly,
            PostSwapState::Concentrated(scalars) => {
                CapturedSwapState::Concentrated(CapturedSwapScalars {
                    sqrt_price_x96: scalars.sqrt_price_x96,
                    liquidity: scalars.liquidity,
                    tick: scalars.tick,
                })
            }
        },
    }
}

/// The payload failure row back into the engine's inline-sim failure — the
/// inverse of the `failure` projection in [`payload_row`].
fn inline_sim_failure(failure: &PayloadFailure) -> InlineSimFailure {
    InlineSimFailure {
        fail_index: failure.fail_index,
        revert_data: failure.revert_data.to_vec(),
        bucket: failure.bucket.clone(),
        reverting_frame: failure
            .reverting_frame
            .as_ref()
            .map(payload_reverting_frame),
        zero_capital: failure.zero_capital,
        log_hook_firings: failure.log_hook_firings,
        reverted_swaps: failure
            .reverted_swaps
            .as_ref()
            .map(|swaps| swaps.iter().map(captured_swap_row).collect()),
        call_trace: failure.call_trace.clone(),
    }
}

/// The engine's attributed failing frame in the payload's primitive mirror —
/// field for field, so nothing the engine attributed is dropped crossing in.
fn payload_reverting_frame(frame: &RevertingFrame) -> InlineRevertingFrame {
    InlineRevertingFrame {
        depth: frame.depth,
        target: frame.target,
        selector: frame.selector,
        pool_id: frame.pool_id,
        revert_data: frame.revert_data.to_vec(),
        label: frame.label.clone(),
        outcome_kind: frame.outcome_kind,
        gas_used: frame.gas_used,
    }
}

/// The payload's frame mirror back in the engine's own record — the inverse of
/// [`payload_reverting_frame`], so the pair round-trips.
fn engine_reverting_frame(frame: &InlineRevertingFrame) -> RevertingFrame {
    RevertingFrame {
        depth: frame.depth,
        target: frame.target,
        selector: frame.selector,
        pool_id: frame.pool_id,
        revert_data: alloy::primitives::Bytes::from(frame.revert_data.clone()),
        label: frame.label.clone(),
        outcome_kind: frame.outcome_kind,
        gas_used: frame.gas_used,
    }
}

/// Build one batch's executor work from a consumed result batch and the session
/// clock.
///
/// The `fresh` and `updated` engine rows join the raw batch; the inline-sim
/// payloads join in path-id order (a deterministic record order for the drain).
/// The payload rows' path ids ARE the batch-local payload-served set the
/// assembly reads — per-entry presence decides, so a mixed batch only degrades
/// the payload-less entries.
#[must_use]
pub fn batch_work(
    batch: &ResultBatch,
    clock: &BlockClock,
    deployment_id: degenbot_execution::DeploymentId,
) -> BatchWork {
    let rows: Vec<RawResult> = batch
        .fresh
        .iter()
        .chain(batch.updated.iter())
        .map(|(path_id, result)| raw_row(*path_id, result, batch.solve_block))
        .collect();
    let mut payload_ids: Vec<u64> = batch.payloads.keys().copied().collect();
    payload_ids.sort_unstable();
    let payloads = payload_ids
        .iter()
        .filter_map(|id| {
            batch
                .payloads
                .get(id)
                .map(|sim| payload_row(sim, deployment_id))
        })
        .collect();
    BatchWork {
        rows,
        payloads,
        based_on: batch.solve_anchor,
        execution_block: clock.current_block,
        base_fee_next: clock.base_fee_next,
        block_timestamp: clock.block_timestamp,
        block_priority_fees: None,
        lineage: batch.lineage.clone(),
    }
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::default_trait_access,
    reason = "the consumer's unit tests drive scripted sources and assert on the typed product; the payload map's hashbrown value type is not nameable without a direct dep"
)]
mod tests {
    use super::*;

    use std::time::Duration;

    /// A partial fee window is ABSENT, not zero: publishing a missing p10 as 0
    /// prices the batch off a percentile the window never carried.
    #[test]
    fn a_priority_fee_window_missing_a_percentile_is_absent() {
        let mut ring = std::collections::BTreeMap::new();
        let mut only_p50 = std::collections::BTreeMap::new();
        only_p50.insert(50u64, 2_500_000_000u128);
        ring.insert(9u64, only_p50);

        assert!(
            block_priority_fees_from(&ring).is_none(),
            "a ring holding only p50 carries no usable sample"
        );

        let mut both = std::collections::BTreeMap::new();
        both.insert(10u64, 1_000_000_000u128);
        both.insert(50u64, 2_500_000_000u128);
        ring.insert(10u64, both);

        let fees = block_priority_fees_from(&ring).expect("both percentiles present");
        assert_eq!(fees.block, 10, "the newest sample is the one carried");
        assert_eq!(fees.p10, alloy::primitives::U256::from(1_000_000_000u64));
        assert_eq!(fees.p50, alloy::primitives::U256::from(2_500_000_000u64));
    }

    use degenbot_submission::{SimFuture, SimLeaf, SubmitFuture, SubmitLeaf};

    use crate::executor::SimStageOutput;

    /// A source that never yields — the stall watchdog's own scenario.
    struct SilentSource;

    impl EventFeed for SilentSource {
        fn recv(&mut self) -> Pin<Box<dyn Future<Output = Option<SessionEvent>> + Send + '_>> {
            Box::pin(std::future::pending())
        }
    }

    fn empty_batch(solve_block: u64) -> ResultBatch {
        ResultBatch {
            solve_block,
            solve_anchor: None,
            timestamp: 0,
            base_fee_per_gas: None,
            gas_used: 0,
            gas_limit: 0,
            fresh: Vec::new(),
            updated: Vec::new(),
            expired: Vec::new(),
            removed: Vec::new(),
            payloads: Default::default(),
            lineage: degenbot_bot::telemetry::BlockLineage::unattached(solve_block),
        }
    }

    fn anchor(number: u64) -> degenbot_core::canonical_head::ChainAnchor {
        degenbot_core::canonical_head::ChainAnchor::new(
            1,
            number,
            alloy::primitives::B256::with_last_byte(0xaa),
            alloy::primitives::B256::with_last_byte(0xbb),
        )
        .expect("the fixture solve anchor names its chain, its hash, and its parent")
    }

    /// An empty batch whose solve resolved the exact anchor of `solve_block` —
    /// the shape the engine publishes for an anchored solve.
    fn anchored_batch(solve_block: u64) -> ResultBatch {
        ResultBatch {
            solve_anchor: Some(anchor(solve_block)),
            lineage: degenbot_bot::telemetry::BlockLineage::unattached(solve_block)
                .with_anchor(anchor(solve_block)),
            ..empty_batch(solve_block)
        }
    }

    fn solve_result(optimal_input: u64, profit: u64) -> SolvePathResult {
        SolvePathResult {
            optimal_input: alloy::primitives::U256::from(optimal_input),
            profit: alloy::primitives::U256::from(profit),
            hop_outputs: vec![
                alloy::primitives::U256::from(profit),
                alloy::primitives::U256::from(profit * 2),
            ],
            consumed_inputs: vec![
                alloy::primitives::U256::from(optimal_input),
                alloy::primitives::U256::from(optimal_input),
            ],
            state_nonces: vec![1, 2],
            ..Default::default()
        }
    }

    fn block(number: u64, timestamp: u64) -> BlockNotification {
        BlockNotification {
            number,
            timestamp,
            base_fee_per_gas: Some(1_000_000_000),
            gas_used: 15_000_000,
            gas_limit: 30_000_000,
        }
    }

    /// A zero gas target with zero usage is the unchanged branch: the clock
    /// moves and prices the block at the parent fee.
    #[test]
    fn clock_prices_a_zero_limit_header_with_no_usage() {
        let mut clock = BlockClock::default();
        let header = BlockNotification {
            gas_used: 0,
            gas_limit: 0,
            ..block(1, 5)
        };
        assert!(clock.advance(&header));
        assert_eq!(clock.current_block, 1);
        assert_eq!(clock.base_fee_next, 1_000_000_000);
    }

    /// A header that used gas under a zero gas target has no divisor for the
    /// delta, so the clock refuses it and stays where it was.
    #[test]
    fn clock_refuses_a_header_with_no_priceable_target() {
        let mut clock = BlockClock::default();
        let header = BlockNotification {
            gas_used: 1,
            gas_limit: 1,
            ..block(1, 5)
        };
        assert!(!clock.advance(&header));
        assert_eq!(clock, BlockClock::default());
    }

    /// Header acceptance is strict-monotone: an equal-number header (the same
    /// epoch delivered twice) and an older header are both refused, while a
    /// strictly newer header advances.
    #[test]
    fn clock_accepts_only_strictly_increasing_headers() {
        let mut clock = BlockClock::default();
        assert!(clock.advance(&block(100, 1_000)));
        let accepted = clock;

        assert!(
            !clock.advance(&block(100, 2_000)),
            "the same epoch delivered twice must not be accepted"
        );
        assert_eq!(
            clock, accepted,
            "a repeated header cannot rewrite the clock"
        );

        assert!(
            !clock.advance(&block(99, 3_000)),
            "an older header cannot rewind the clock"
        );
        assert_eq!(clock, accepted, "an older header cannot rewrite the clock");

        assert!(clock.advance(&block(101, 4_000)));
        assert_eq!(clock.current_block, 101);
        assert_eq!(clock.block_timestamp, 4_000);
    }

    /// The fake sim leaf: it fails on the marked block and signals every pass,
    /// so a test can sequence the next event after that pass.
    struct SignallingSim {
        fail_on: Option<u64>,
        passed: Arc<tokio::sync::Notify>,
    }

    impl SimLeaf<BatchWork, SimStageOutput> for SignallingSim {
        fn simulate<'a>(&'a self, work: &'a BatchWork) -> SimFuture<'a, SimStageOutput> {
            let fail_on = self.fail_on;
            let passed = Arc::clone(&self.passed);
            let block = work.execution_block;
            Box::pin(async move {
                passed.notify_one();
                if fail_on == Some(block) {
                    return Err(format!("sim leaf failed at block {block}"));
                }
                Ok(Some(SimStageOutput {
                    outcomes: Vec::new(),
                    submit_candidates: Vec::new(),
                }))
            })
        }
    }

    struct NoopSubmit;

    impl SubmitLeaf<BatchWork, SimStageOutput> for NoopSubmit {
        fn submit<'a>(
            &'a self,
            _work: &'a BatchWork,
            _outcome: &'a SimStageOutput,
        ) -> SubmitFuture<'a> {
            Box::pin(async { Ok(()) })
        }
    }

    /// The session tests' one deployment identity.
    fn deployment_id() -> degenbot_execution::DeploymentId {
        degenbot_execution::DeploymentId::new(1)
    }

    fn fake_executor(fail_on: Option<u64>, passed: Arc<tokio::sync::Notify>) -> Arc<BatchExecutor> {
        let (tx, rx) = mpsc::unbounded_channel();
        Arc::new(BatchExecutor::from_leaves(
            1,
            deployment_id(),
            crate::policy::SubmissionPolicy::NonSubmitting,
            Arc::new(SignallingSim { fail_on, passed }),
            Arc::new(NoopSubmit),
            tx,
            rx,
        ))
    }

    fn consumer(
        executor: Arc<BatchExecutor>,
        allow_quiet_end: bool,
    ) -> (SessionConsumer, Heartbeat) {
        let heartbeat = Heartbeat::new();
        let policy = ConsumerPolicy {
            allow_quiet_end,
            heartbeat: Some(heartbeat.clone()),
            progress: SessionProgress::new(),
        };
        (
            SessionConsumer::new(
                executor,
                SessionClock::new(Arc::new(Mutex::new(Dispatcher::for_block(0)))),
                policy,
            ),
            heartbeat,
        )
    }

    /// The seam extraction's row shape: an engine solve row is the executor's
    /// raw row, and a `U256` above `u128` saturates instead of wrapping (the
    /// executor's threshold arithmetic is `u128`).
    #[test]
    fn raw_row_projects_the_engine_row_with_u128_saturation() {
        let row = raw_row(9, &solve_result(500, 42), 100);
        assert_eq!(row.path_id, 9);
        assert_eq!(row.optimal_input, 500);
        assert_eq!(row.profit, 42);
        assert_eq!(row.hop_outputs, vec![42, 84]);
        assert_eq!(row.consumed_inputs, vec![500, 500]);
        assert_eq!(row.solve_block, 100);
        assert_eq!(row.state_nonces, vec![1, 2]);

        let huge = degenbot_pools::solve::SolvePathResult {
            optimal_input: alloy::primitives::U256::MAX,
            profit: alloy::primitives::U256::from(1_u64),
            hop_outputs: vec![alloy::primitives::U256::MAX],
            consumed_inputs: vec![alloy::primitives::U256::from(1_u64)],
            state_nonces: vec![7],
            ..Default::default()
        };
        let row = raw_row(1, &huge, 100);
        assert_eq!(row.optimal_input, u128::MAX, "a u128 overflow saturates");
        assert_eq!(row.hop_outputs, vec![u128::MAX]);
    }

    fn inline_sim_result() -> degenbot_bot::arb_engine::SimulatedPathResult {
        degenbot_bot::arb_engine::SimulatedPathResult {
            path_id: 4,
            gross_profit: alloy::primitives::U256::from(1_000_u64),
            net_profit: alloy::primitives::U256::from(900_u64),
            gas_used: 300_000,
            priority_fee: 2,
            base_fee_next: 7,
            execute_calldata: vec![0xde, 0xad],
            access_list: Some(vec![degenbot_bot::arb_engine::AccessListRow {
                address: degenbot_core::address_utils::parse_address(
                    "0x1111111111111111111111111111111111111111",
                )
                .unwrap(),
                storage_keys: vec![alloy::primitives::U256::from(3_u64)],
            }]),
            captured_swaps: vec![degenbot_bot::arb_engine::CapturedSwapRow {
                emitter: degenbot_core::address_utils::parse_address(
                    "0x4444444444444444444444444444444444444444",
                )
                .unwrap(),
                family: degenbot_bot::arb_engine::InlineSwapFamily::V2,
                amount0: alloy::primitives::I256::try_from(-1_000_i128).unwrap(),
                amount1: alloy::primitives::I256::try_from(3_000_i128).unwrap(),
                state: degenbot_bot::arb_engine::CapturedSwapState::AmountsOnly,
            }],
            hop_count: 2,
            failure: Some(degenbot_bot::arb_engine::InlineSimFailure {
                fail_index: Some(3),
                revert_data: vec![0x01, 0x02],
                bucket: "no-profit".to_string(),
                reverting_frame: None,
                zero_capital: None,
                // The capture diagnostics a seam-capture record carries: an
                // inspector counted hook firings and traced frames, and swaps
                // never reverted — so each figure is STATED, not absent.
                // `the_payload_row_and_the_simulated_path_are_inverse` drives
                // this whole record through both directions, so a projection
                // that dropped one fails there rather than only in the
                // forward-only assertion below.
                log_hook_firings: Some(7),
                reverted_swaps: Some(Vec::new()),
                call_trace: Some(vec!["1,no-profit,0x01020304,success,21000".to_string()]),
            }),
        }
    }

    /// Every payload field crosses: the calldata bytes, the access-list rows
    /// decoded back into the RPC shape, the failure record, and the sim's own
    /// capture (the failure dump's ACTUAL half).
    #[test]
    fn payload_row_projects_the_inline_sim_row() {
        let sim = inline_sim_result();
        let row = payload_row(&sim, deployment_id());
        assert_eq!(row.candidate_id.path_id(), 4);
        assert_eq!(row.net_profit, alloy::primitives::U256::from(900_u64));
        assert_eq!(row.gas_used, 300_000);
        assert_eq!(row.base_fee_next, 7);
        assert_eq!(row.execute_calldata.as_ref(), &[0xde, 0xad][..]);
        let list = row.access_list.expect("the access list projects");
        assert_eq!(list.0.len(), 1);
        assert_eq!(
            list.0[0].storage_keys,
            vec![alloy::primitives::B256::from(
                alloy::primitives::U256::from(3_u64)
            )]
        );
        let failure = row.failure.expect("the failure projects");
        assert_eq!(failure.bucket, "no-profit");
        assert_eq!(failure.fail_index, Some(3));
        assert_eq!(failure.revert_data.as_ref(), &[0x01, 0x02][..]);
        // The three capture diagnostics cross too: a hook count, a CLASSIFIED
        // (empty) reverted set, and a traced frame list — each stated, so a
        // projection that dropped them would fail here instead of rendering a
        // failure dump that reasons from absent evidence.
        assert_eq!(failure.log_hook_firings, Some(7));
        assert_eq!(failure.reverted_swaps, Some(Vec::new()));
        assert_eq!(
            failure.call_trace,
            Some(vec!["1,no-profit,0x01020304,success,21000".to_string()])
        );
        assert_eq!(row.captured_swaps.len(), 1);
        assert_eq!(
            row.captured_swaps[0].family,
            degenbot_simulation::sim::capture::SwapFamily::V2
        );
        assert_eq!(
            row.captured_swaps[0].amount0,
            alloy::primitives::I256::try_from(-1_000_i128).unwrap()
        );

        let healthy = degenbot_bot::arb_engine::SimulatedPathResult {
            failure: None,
            access_list: None,
            ..sim
        };
        let row = payload_row(&healthy, deployment_id());
        assert!(row.failure.is_none());
        assert!(row.access_list.is_none());
    }

    /// A revert failure carrying an attributed frame — the attribution half the
    /// inverse pair must keep across both directions.
    fn inline_sim_result_with_frame() -> degenbot_bot::arb_engine::SimulatedPathResult {
        use degenbot_bot::arb_engine::InlineRevertingFrame;

        degenbot_bot::arb_engine::SimulatedPathResult {
            failure: Some(degenbot_bot::arb_engine::InlineSimFailure {
                fail_index: Some(0),
                revert_data: vec![0xca, 0xfe, 0xba, 0xbe],
                bucket: "unknown:0xcafebabe".to_string(),
                reverting_frame: Some(InlineRevertingFrame {
                    depth: 2,
                    target: alloy::primitives::Address::repeat_byte(0x42),
                    selector: [0xca, 0xfe, 0xba, 0xbe],
                    pool_id: Some(alloy::primitives::B256::repeat_byte(0x9d)),
                    revert_data: vec![0xca, 0xfe, 0xba, 0xbe],
                    label: "unknown:0xcafebabe".to_string(),
                    outcome_kind: "revert",
                    gas_used: 42,
                }),
                zero_capital: None,
                log_hook_firings: None,
                reverted_swaps: None,
                call_trace: None,
            }),
            ..inline_sim_result()
        }
    }

    /// A zero-capital refusal carrying its typed deficit — the refusal half the
    /// inverse pair must keep (a record with neither field would round-trip
    /// green while both new fields were dropped).
    fn inline_sim_result_with_deficit() -> degenbot_bot::arb_engine::SimulatedPathResult {
        degenbot_bot::arb_engine::SimulatedPathResult {
            failure: Some(degenbot_bot::arb_engine::InlineSimFailure {
                fail_index: None,
                revert_data: Vec::new(),
                bucket: "insolvent-zero-capital".to_string(),
                reverting_frame: None,
                log_hook_firings: None,
                reverted_swaps: None,
                call_trace: None,
                zero_capital: Some(degenbot_execution::ZeroCapitalDeficit {
                    asset: degenbot_core::address_utils::parse_address(
                        "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2",
                    )
                    .unwrap(),
                    required: 1_000,
                    available: 250,
                }),
            }),
            ..inline_sim_result()
        }
    }

    /// The swap-row mirror preserves the family-tagged post-swap state in both
    /// directions: V2's absence stays `AmountsOnly` (never a zero measurement)
    /// and V3/V4's concentrated scalars survive verbatim.
    #[test]
    fn captured_swap_rows_preserve_absence_and_measured_state() {
        use degenbot_bot::arb_engine::{CapturedSwapScalars, CapturedSwapState};
        use degenbot_simulation::sim::capture::{PostSwapScalars, PostSwapState};

        let v2 = CapturedSwap {
            emitter: alloy::primitives::Address::repeat_byte(0x11),
            family: SwapFamily::V2,
            amount0: alloy::primitives::I256::try_from(-1_000_i128).unwrap(),
            amount1: alloy::primitives::I256::try_from(3_000_i128).unwrap(),
            state: PostSwapState::AmountsOnly,
        };
        let row = captured_swap_row(&v2);
        assert_eq!(row.state, CapturedSwapState::AmountsOnly);
        assert_eq!(captured_swap(&row), v2);

        let v3 = CapturedSwap {
            emitter: alloy::primitives::Address::repeat_byte(0x22),
            family: SwapFamily::V3,
            amount0: alloy::primitives::I256::ONE,
            amount1: alloy::primitives::I256::MINUS_ONE,
            state: PostSwapState::Concentrated(PostSwapScalars {
                sqrt_price_x96: alloy::primitives::U256::from(12_345_u64),
                liquidity: alloy::primitives::U256::from(7_u64),
                tick: -7,
            }),
        };
        let row = captured_swap_row(&v3);
        assert_eq!(
            row.state,
            CapturedSwapState::Concentrated(CapturedSwapScalars {
                sqrt_price_x96: alloy::primitives::U256::from(12_345_u64),
                liquidity: alloy::primitives::U256::from(7_u64),
                tick: -7,
            })
        );
        assert_eq!(captured_swap(&row), v3);
    }

    /// The row and the engine value are ONE field list in two directions: the
    /// scripted session door parses a caller's payload dict into the executor's
    /// row and needs the engine's own payload back to feed the loop, so the
    /// pair is pinned inverse — a field added to either shape fails here rather
    /// than crossing one way only.
    ///
    /// Three failure shapes are exercised: the seam-capture record (a hook
    /// count, an explicitly EMPTY reverted set, and a traced frame list — each
    /// STATED, so the three capture diagnostics are pinned by a presence that a
    /// `None` would hide), a frame-carrying revert, and a deficit-carrying
    /// refusal. A fixture whose fields are all absent round-trips green with
    /// either mapping dropped.
    #[test]
    fn the_payload_row_and_the_simulated_path_are_inverse() {
        for sim in [
            inline_sim_result(),
            inline_sim_result_with_frame(),
            inline_sim_result_with_deficit(),
        ] {
            assert_eq!(
                simulated_path(&payload_row(&sim, deployment_id()), sim.hop_count),
                sim
            );
        }
    }

    /// An inline failure carries the two facts its sim DID produce — the frame
    /// it attributed and the typed capital deficit it refused on — across the
    /// payload boundary and back out of the failure record, instead of the
    /// payload dropping them and the record reporting their absence.
    #[test]
    fn an_inline_failure_round_trips_its_reverting_frame_and_capital_deficit() {
        use degenbot_bot::arb_engine::{InlineRevertingFrame, InlineSimFailure};
        use degenbot_execution::ZeroCapitalDeficit;

        let frame = InlineRevertingFrame {
            depth: 1,
            target: alloy::primitives::Address::repeat_byte(0x42),
            selector: [0xca, 0xfe, 0xba, 0xbe],
            pool_id: Some(alloy::primitives::B256::repeat_byte(0x9d)),
            revert_data: vec![0xca, 0xfe, 0xba, 0xbe],
            label: "unknown:0xcafebabe".to_string(),
            outcome_kind: "revert",
            gas_used: 42,
        };
        let deficit = ZeroCapitalDeficit {
            asset: alloy::primitives::Address::repeat_byte(0x11),
            required: 1_000,
            available: 250,
        };
        let sim = degenbot_bot::arb_engine::SimulatedPathResult {
            failure: Some(InlineSimFailure {
                fail_index: Some(3),
                revert_data: vec![0xca, 0xfe, 0xba, 0xbe],
                bucket: "insolvent-zero-capital".to_string(),
                reverting_frame: Some(frame.clone()),
                zero_capital: Some(deficit),
                log_hook_firings: None,
                reverted_swaps: None,
                call_trace: None,
            }),
            ..inline_sim_result()
        };

        let row = payload_row(&sim, deployment_id());
        let failure = row.failure.as_ref().expect("the failure projects");
        assert_eq!(
            failure.reverting_frame.as_ref(),
            Some(&engine_reverting_frame(&frame)),
            "the payload row carries the frame the sim attributed"
        );
        assert_eq!(
            failure.zero_capital,
            Some(deficit),
            "the payload row carries the typed deficit the sim refused on"
        );

        let detail = row.failure_detail(None).expect("the record renders");
        assert_eq!(
            detail.reverting_frame.as_ref(),
            Some(&engine_reverting_frame(&frame)),
            "the failure record reports the attributed frame"
        );
        assert_eq!(
            detail.zero_capital,
            Some(deficit),
            "the failure record reports the typed deficit"
        );

        assert_eq!(
            simulated_path(&row, sim.hop_count),
            sim,
            "the attribution, the deficit, and the capture diagnostics all cross \
             the boundary in both directions"
        );
    }

    /// The batch's work: `fresh` and `updated` join in stream order, the
    /// payloads join in path-id order (a deterministic record order for the
    /// drain), and every per-block fact rides the session clock.
    #[test]
    fn batch_work_joins_rows_and_orders_payloads_by_path_id() {
        let mut batch = empty_batch(101);
        batch.fresh = vec![(1_u64, solve_result(100, 10))];
        batch.updated = vec![(2_u64, solve_result(200, 20))];
        batch.payloads.insert(
            20_u64,
            degenbot_bot::arb_engine::SimulatedPathResult {
                path_id: 20,
                gross_profit: alloy::primitives::U256::from(2_u64),
                net_profit: alloy::primitives::U256::from(2_u64),
                gas_used: 1,
                priority_fee: 1,
                base_fee_next: 1,
                execute_calldata: Vec::new(),
                access_list: None,
                captured_swaps: Vec::new(),
                hop_count: 1,
                failure: None,
            },
        );
        batch.payloads.insert(
            5_u64,
            degenbot_bot::arb_engine::SimulatedPathResult {
                path_id: 5,
                ..batch.payloads[&20].clone()
            },
        );
        let clock = BlockClock {
            current_block: 101,
            block_timestamp: 1_700_000_101,
            base_fee_next: 1_041_666_666,
        };
        let work = batch_work(&batch, &clock, deployment_id());
        assert_eq!(
            work.rows.iter().map(|r| r.path_id).collect::<Vec<_>>(),
            vec![1, 2],
            "fresh then updated, in stream order"
        );
        assert_eq!(
            work.payloads
                .iter()
                .map(|p| p.candidate_id.path_id())
                .collect::<Vec<_>>(),
            vec![5, 20],
            "payloads join in path-id order"
        );
        assert_eq!(work.execution_block, 101);
        assert_eq!(work.base_fee_next, 1_041_666_666);
        assert_eq!(work.block_timestamp, 1_700_000_101);
        assert!(work.block_priority_fees.is_none());
    }

    /// A removed path leaves the cross-block suppression registry at the batch
    /// the engine removed it in — the entry cannot outlive the id.
    #[tokio::test]
    async fn a_removed_path_leaves_the_suppression_registry() {
        let suppression = Arc::new(Mutex::new(degenbot_submission::PathSuppression::new()));
        {
            let mut registry = suppression.lock().unwrap();
            registry.record_failure(degenbot_execution::CandidateId::new(7, deployment_id()));
            registry.record_failure(degenbot_execution::CandidateId::new(7, deployment_id()));
        }
        let heartbeat = Heartbeat::new();
        let executor = fake_executor(None, Arc::new(tokio::sync::Notify::new()));
        let mut consumer = SessionConsumer::new(
            executor,
            SessionClock::new(Arc::new(Mutex::new(Dispatcher::for_block(0))))
                .with_suppression(Arc::clone(&suppression)),
            ConsumerPolicy {
                allow_quiet_end: true,
                heartbeat: Some(heartbeat),
                progress: SessionProgress::new(),
            },
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(SessionEvent::Block(block(100, 1))).unwrap();
        let mut batch = empty_batch(100);
        batch.removed = vec![7];
        tx.send(SessionEvent::Batch(Box::new(batch))).unwrap();
        drop(tx);

        let report = consumer.consume(&mut rx).await.expect("no leaf failed");
        assert_eq!(report.batches, 1);
        assert_eq!(
            suppression.lock().unwrap().total_suppressed(),
            0,
            "the removed path keeps no suppression entry"
        );
    }

    /// The `ConsumerEnd` translation into the core ranking vocabulary is
    /// owned HERE (the upper crate), and a report whose loop aborted before
    /// the stream closed translates as the consumer failure.
    #[test]
    fn the_consumer_end_translates_into_the_core_outcome_vocabulary() {
        use degenbot_bot::arb_engine::ConsumerOutcome;
        assert_eq!(
            ConsumerOutcome::from(ConsumerEnd::QuietEnd),
            ConsumerOutcome::QuietEnd
        );
        assert_eq!(
            ConsumerOutcome::from(ConsumerEnd::PumpStopped),
            ConsumerOutcome::PumpStopped
        );
        let quiet = ConsumerReport {
            end: Some(ConsumerEnd::QuietEnd),
            ..Default::default()
        };
        assert_eq!(ConsumerOutcome::from(&quiet), ConsumerOutcome::QuietEnd);
        let stopped = ConsumerReport {
            end: Some(ConsumerEnd::PumpStopped),
            ..Default::default()
        };
        assert_eq!(
            ConsumerOutcome::from(&stopped),
            ConsumerOutcome::PumpStopped
        );
        let aborted = ConsumerReport::default();
        assert_eq!(ConsumerOutcome::from(&aborted), ConsumerOutcome::Failed);
    }

    /// Each refusal is stamped with its OWN kind and message at the core
    /// constructor that raises it: a spent claim is not an unattached consumer,
    /// so it never borrows the no-session text.
    #[test]
    fn the_refusal_constructors_carry_their_own_kind_and_message() {
        let no_session = unattached("resume");
        assert_eq!(no_session.error.kind, ConsumerErrorKind::NoSession);
        assert_eq!(
            no_session.error.detail,
            "the session consumer has no attached session to resume"
        );
        assert!(no_session.teardown.is_none());

        let spent = claim_spent("resume");
        assert_eq!(spent.error.kind, ConsumerErrorKind::ClaimSpent);
        assert_eq!(
            spent.error.detail,
            "the consumer's claim was already used; resume refused"
        );
        assert!(spent.teardown.is_none());

        let attached = already_attached();
        assert_eq!(attached.kind, ConsumerErrorKind::AlreadyAttached);
        assert_eq!(
            attached.detail,
            "the session consumer already has an attached session; a second attach \
             refuses replacement"
        );
        assert_eq!(attached.batch_index, 0);
        assert_eq!(attached.report, ConsumerReport::default());
    }

    /// The loud-abort rule's placement: a stored leaf failure stops the loop
    /// BEFORE the next batch reaches the lane. The source is sequenced on the
    /// leaf's own signal, so the ordering is the contract, not a race.
    #[tokio::test]
    async fn a_stored_leaf_failure_aborts_before_the_next_enqueue() {
        let passed = Arc::new(tokio::sync::Notify::new());
        let executor = fake_executor(Some(100), Arc::clone(&passed));
        let (mut consumer, _heartbeat) = consumer(Arc::clone(&executor), true);
        let (tx, mut rx) = mpsc::unbounded_channel();

        tx.send(SessionEvent::Block(block(100, 1))).unwrap();
        tx.send(SessionEvent::Batch(Box::new(empty_batch(100))))
            .unwrap();
        // The next event waits for the failing batch's pass through the leaf AND
        // the lane's stored failure fact (observed through the executor's own
        // `failure()`), so the loop's check has a stored failure to find without
        // a scheduler sleep standing in for it.
        let executor_for_signal = Arc::clone(&executor);
        tokio::spawn(async move {
            passed.notified().await;
            while executor_for_signal.failure().is_none() {
                tokio::task::yield_now().await;
            }
            tx.send(SessionEvent::Batch(Box::new(empty_batch(100))))
                .unwrap();
            drop(tx);
        });

        let error = consumer
            .consume(&mut rx)
            .await
            .expect_err("the leaf failed");
        assert_eq!(
            error.batch_index, 1,
            "the failure surfaced after the one batch"
        );
        assert_eq!(error.detail, "sim leaf failed at block 100");
        assert_eq!(
            error.kind,
            ConsumerErrorKind::LeafFailure,
            "a lane failure is the leaf class"
        );
        assert_eq!(
            executor.enqueued(),
            1,
            "the second batch never reached the lane"
        );
    }

    /// A lane that is already CLOSED declines the batch: nothing reaches it,
    /// and the loop ends on the pump's unintended end rather than a leaf
    /// failure no leaf produced. The second `quiesce` proves the lane's
    /// shutdown is idempotent from the consumer's side too.
    #[tokio::test]
    async fn a_closed_lane_declines_the_batch_and_ends_the_pump() {
        let executor = fake_executor(None, Arc::new(tokio::sync::Notify::new()));
        executor.shutdown().await.expect("no leaf failed");
        let (mut consumer, _heartbeat) = consumer(Arc::clone(&executor), true);

        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(SessionEvent::Batch(Box::new(empty_batch(100))))
            .unwrap();
        drop(tx);

        let report = consumer
            .consume(&mut rx)
            .await
            .expect("a closed lane is not a leaf failure");
        assert_eq!(
            report.batches, 0,
            "the declined batch never entered the lane"
        );
        assert_eq!(report.end, Some(ConsumerEnd::PumpStopped));
        assert_eq!(report.end_of_stream, 0);
        assert_eq!(executor.enqueued(), 0);
    }

    /// A lane that already FAILED declines later batches, and the loop's
    /// verdict is the lane's own authoritative failure text — never a
    /// paraphrased refusal, and never a clean end.
    #[tokio::test]
    async fn a_failed_lane_declines_later_batches_with_its_own_failure() {
        let passed = Arc::new(tokio::sync::Notify::new());
        let executor = fake_executor(Some(100), Arc::clone(&passed));
        let (mut consumer, _heartbeat) = consumer(Arc::clone(&executor), true);

        // The first stream's batch fails in the sim leaf, so the end-of-stream
        // quiesce reports the leaf's own text.
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(SessionEvent::Block(block(100, 1))).unwrap();
        tx.send(SessionEvent::Batch(Box::new(empty_batch(100))))
            .unwrap();
        drop(tx);
        let first = consumer
            .consume(&mut rx)
            .await
            .expect_err("the leaf failed");
        assert_eq!(first.kind, ConsumerErrorKind::LeafFailure);
        assert_eq!(first.detail, "sim leaf failed at block 100");

        // The second stream meets a terminal lane: the batch is declined, and
        // the loop surfaces the SAME failure instead of inventing one.
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(SessionEvent::Batch(Box::new(empty_batch(100))))
            .unwrap();
        drop(tx);
        let second = consumer
            .consume(&mut rx)
            .await
            .expect_err("the lane is terminal");
        assert_eq!(second.kind, ConsumerErrorKind::LeafFailure);
        assert_eq!(second.detail, "sim leaf failed at block 100");
        assert_eq!(second.batch_index, 0);
        assert_eq!(
            executor.enqueued(),
            1,
            "the declined batch never entered the lane"
        );
    }

    /// The stall watchdog observes ACTUAL stream activity: a silent source
    /// feeds no beat, so the core detection trips while the loop stays parked.
    #[tokio::test]
    async fn a_silent_source_feeds_no_beat_and_the_stall_watchdog_trips() {
        let executor = fake_executor(None, Arc::new(tokio::sync::Notify::new()));
        let (mut consumer, heartbeat) = consumer(executor, true);
        let mut source = SilentSource;

        let detection = degenbot_bot::arb_engine::SessionEndDetection::stall(
            heartbeat.clone(),
            Duration::from_millis(50),
        );
        let facts = detection.facts().clone();
        let mut loop_future = Box::pin(consumer.consume(&mut source));

        let cause = tokio::select! {
            cause = facts.wait() => cause,
            // A diverging arm is how a mandatory-hold assert is spelled inside
            // the race: the loop future resolving is the outcome this test rules
            // out, so the arm fails the test as unreachable-by-contract.
            report = &mut loop_future => unreachable!("the silent source must not end: {report:?}"),
        };
        assert_eq!(
            cause,
            degenbot_bot::arb_engine::SessionEndCause::StallWatchdogTripped
        );
        assert_eq!(heartbeat.seq(), 0, "no event arrived, so nothing beat");
    }

    /// Every flowing event beats: one block and one batch feed the watchdog, so
    /// the window that trips a silent source stays alive here.
    #[tokio::test]
    async fn stream_activity_feeds_the_watchdog() {
        let executor = fake_executor(None, Arc::new(tokio::sync::Notify::new()));
        let (mut consumer, heartbeat) = consumer(executor, true);
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(SessionEvent::Block(block(100, 1))).unwrap();
        tx.send(SessionEvent::Batch(Box::new(empty_batch(100))))
            .unwrap();
        drop(tx);

        let detection = degenbot_bot::arb_engine::SessionEndDetection::stall(
            heartbeat.clone(),
            Duration::from_secs(1),
        );
        assert_eq!(detection.facts().current(), None);

        let report = consumer.consume(&mut rx).await.expect("no leaf failed");
        assert_eq!(heartbeat.seq(), 2, "one beat per received event");
        assert_eq!(report.blocks, 1);
        assert_eq!(report.batches, 1);
    }

    /// The clock is the stream's `Block` arm and nothing else: a batch never
    /// advances it, so a batch's own `solve_block` cannot move the session's
    /// view (and a stale batch is counted, then consumed at the clock's block).
    #[tokio::test]
    async fn the_block_arm_owns_the_clock_and_a_stale_batch_is_counted() {
        let executor = fake_executor(None, Arc::new(tokio::sync::Notify::new()));
        let (mut consumer, _heartbeat) = consumer(executor, true);
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(SessionEvent::Block(block(100, 1_700_000_100)))
            .unwrap();
        tx.send(SessionEvent::Batch(Box::new(empty_batch(99))))
            .unwrap();
        tx.send(SessionEvent::Batch(Box::new(empty_batch(101))))
            .unwrap();
        drop(tx);

        let report = consumer.consume(&mut rx).await.expect("no leaf failed");
        assert_eq!(report.blocks, 1);
        assert_eq!(report.batches, 2);
        assert_eq!(
            report.stale_batches, 1,
            "block 99's batch is behind the clock"
        );
        assert_eq!(
            consumer.clock().current_block,
            100,
            "a batch never moves the clock"
        );
    }

    /// The batch's solve anchor rides its work beside the consumer clock: an
    /// interleaved N/N+1 pair keeps two distinct solve identities while both
    /// are executed at the clock's block (ADR-105 D10).
    #[test]
    fn an_interleaved_pair_keeps_its_own_solve_anchor_beside_the_consumer_clock() {
        let clock = BlockClock {
            current_block: 101,
            block_timestamp: 7,
            base_fee_next: 11,
        };
        let n = anchored_batch(100);
        let n_plus_one = anchored_batch(101);
        let deployment = degenbot_execution::DeploymentId::new(1);
        let first = batch_work(&n, &clock, deployment);
        let second = batch_work(&n_plus_one, &clock, deployment);

        assert_eq!(
            first.based_on,
            Some(anchor(100)),
            "the N work names N's solve block"
        );
        assert_eq!(
            second.based_on,
            Some(anchor(101)),
            "the N+1 work names N+1's solve block"
        );
        assert_ne!(first.based_on, second.based_on, "never one shared identity");
        assert_eq!(
            first.execution_block, 101,
            "the executor clock is the consumer's block, not the solve's"
        );
        assert_eq!(second.execution_block, 101);
        assert_eq!(
            first.lineage.anchor(),
            first.based_on,
            "the work's lineage references the SAME solve anchor"
        );
        assert_eq!(first.lineage.block(), 100);
    }

    /// The stale-batch policy is unchanged: a behind-the-clock batch is counted
    /// and still consumed at the clock's block, carrying ITS OWN solve anchor.
    #[test]
    fn a_stale_batch_keeps_its_own_solve_anchor_and_the_clock_still_owns_placement() {
        let clock = BlockClock {
            current_block: 101,
            block_timestamp: 7,
            base_fee_next: 11,
        };
        assert!(clock.is_stale(100), "the batch is behind the clock");
        let work = batch_work(
            &anchored_batch(100),
            &clock,
            degenbot_execution::DeploymentId::new(1),
        );
        assert_eq!(
            work.based_on,
            Some(anchor(100)),
            "staleness does not rewrite the solve identity"
        );
        assert_eq!(
            work.execution_block, 101,
            "and consumption still places the work at the clock's block"
        );
    }

    /// Teardown's end verdict is the policy value's: the same stream end is a
    /// quiet end for a session that stops itself and a loud pump stop for a
    /// supervised one.
    #[tokio::test]
    async fn the_end_verdict_follows_the_quiet_end_policy() {
        for (allow_quiet_end, expected) in [
            (true, ConsumerEnd::QuietEnd),
            (false, ConsumerEnd::PumpStopped),
        ] {
            let executor = fake_executor(None, Arc::new(tokio::sync::Notify::new()));
            let (mut consumer, _heartbeat) = consumer(executor, allow_quiet_end);
            let (tx, mut rx) = mpsc::unbounded_channel::<SessionEvent>();
            drop(tx);
            let report = consumer.consume(&mut rx).await.expect("no leaf failed");
            assert_eq!(report.end, Some(expected));
            assert_eq!(report.end_of_stream, 1);
        }
    }

    /// The offline transport the repeat-header probe counts through.
    ///
    /// `fetch_fee_history` takes the CONCRETE `AlloyProvider`, so the transport
    /// is the only seam a counting double can ride. It answers `eth_feeHistory`
    /// with a valid one-block reward window — the sample must be recordable, not
    /// merely attempted — and refuses every other method like the crate's shared
    /// fixture does.
    #[derive(Clone)]
    struct CountingFeeTransport {
        fee_calls: Arc<std::sync::atomic::AtomicU64>,
    }

    impl tower::Service<alloy::rpc::json_rpc::RequestPacket> for CountingFeeTransport {
        type Response = alloy::rpc::json_rpc::ResponsePacket;
        type Error = alloy::transports::TransportError;
        type Future = alloy::transports::TransportFut<'static>;

        fn poll_ready(
            &mut self,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: alloy::rpc::json_rpc::RequestPacket) -> Self::Future {
            use alloy::rpc::json_rpc::{
                ErrorPayload, RequestPacket, Response, ResponsePacket, ResponsePayload,
                SerializedRequest,
            };
            use serde_json::value::to_raw_value;

            let fee_calls = Arc::clone(&self.fee_calls);
            Box::pin(async move {
                let respond = |req: &SerializedRequest| -> Response {
                    let payload = if req.method() == "eth_feeHistory" {
                        fee_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        ResponsePayload::Success(
                            to_raw_value(&serde_json::json!({
                                "oldestBlock": "0x63",
                                "baseFeePerGas": ["0x3b9aca00", "0x3b9aca00"],
                                "gasUsedRatio": [0.5],
                                "reward": [["0x1", "0x2"]],
                            }))
                            .expect("valid JSON value"),
                        )
                    } else {
                        ResponsePayload::Failure(ErrorPayload {
                            code: -32601,
                            message: format!("method not found: {}", req.method()).into(),
                            data: None,
                        })
                    };
                    Response {
                        id: req.id().clone(),
                        payload,
                    }
                };
                Ok(match req {
                    RequestPacket::Single(single) => ResponsePacket::Single(respond(&single)),
                    RequestPacket::Batch(batch) => {
                        ResponsePacket::Batch(batch.iter().map(respond).collect())
                    }
                })
            })
        }
    }

    /// The offline provider the probe reads fee history through: every
    /// `eth_feeHistory` request lands in `fee_calls`.
    fn counting_fee_provider(fee_calls: Arc<std::sync::atomic::AtomicU64>) -> AlloyProvider {
        let client = alloy::rpc::client::RpcClient::new(CountingFeeTransport { fee_calls }, true);
        let root: alloy::providers::RootProvider = alloy::providers::RootProvider::new(client);
        AlloyProvider::from_provider(
            Arc::new(root) as Arc<dyn alloy::providers::Provider<alloy::network::Ethereum>>
        )
    }

    /// A consumed batch counts itself but never moves the progress block clock:
    /// streaming delivery fans one accepted block out into many batches, and
    /// the block count is the accepted-header count.
    #[test]
    fn a_batch_does_not_move_the_progress_block_clock() {
        let progress = SessionProgress::new();
        progress.note_block(10);
        progress.note_batch();
        progress.note_batch();
        assert_eq!(progress.batches(), 2);
        assert_eq!(progress.blocks(), 1);
        assert_eq!(progress.current_block(), 10);
    }

    /// INV-T5 invariant: one header advances the session's epoch exactly once.
    ///
    /// Strict-monotone header acceptance is owned by `BlockClock`: an
    /// equal-number (or older) header is refused before `accept_block` counts
    /// it, rewrites the dispatcher's block time/current block, or spawns the
    /// advisory `eth_feeHistory` sample. The stream publishes one
    /// `SessionEvent::Block` arm per delivered header, so de-duplication cannot
    /// be left to the producer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn probe_a_repeated_header_does_not_recount_the_epoch() {
        let fee_calls = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let dispatcher = Arc::new(Mutex::new(Dispatcher::for_block(0)));
        let progress = SessionProgress::new();
        let mut consumer = SessionConsumer::new(
            fake_executor(None, Arc::new(tokio::sync::Notify::new())),
            SessionClock::new(Arc::clone(&dispatcher)).with_fee_history(FeeHistoryPolicy {
                provider: Arc::new(counting_fee_provider(Arc::clone(&fee_calls))),
                block_count: 1,
                percentiles: vec![10.0, 50.0],
            }),
            ConsumerPolicy {
                allow_quiet_end: true,
                heartbeat: None,
                progress: progress.clone(),
            },
        );

        let (tx, mut rx) = mpsc::unbounded_channel();
        // ONE epoch delivered twice: the same header on two Block arms.
        tx.send(SessionEvent::Block(block(100, 1_700_000_100)))
            .unwrap();
        tx.send(SessionEvent::Block(block(100, 1_700_000_100)))
            .unwrap();
        drop(tx);

        let report = consumer.consume(&mut rx).await.expect("no leaf failed");
        // The samples are fire-and-forget on the shared runtime, so wait for the
        // request count to settle instead of assuming every spawn already ran.
        let mut sampled = 0;
        for _ in 0..200 {
            sampled = fee_calls.load(std::sync::atomic::Ordering::SeqCst);
            if sampled >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Every observation rides the message: the red-side evidence is the
        // whole set, not whichever counter the first assertion reached.
        let observed = format!(
            "report.blocks={}, progress.blocks()={}, eth_feeHistory samples={sampled}",
            report.blocks,
            progress.blocks()
        );
        assert_eq!(report.blocks, 1, "one epoch was accepted twice: {observed}");
        assert_eq!(
            progress.blocks(),
            1,
            "the distinct-block progress view counted the epoch twice"
        );
        assert_eq!(
            sampled, 1,
            "the epoch's header spawned {sampled} eth_feeHistory samples"
        );
        assert_eq!(
            dispatcher.lock().unwrap().block_timestamp_for(100),
            Some(1_700_000_100),
            "the accepted header's block time is recorded on the dispatcher"
        );
    }
}
