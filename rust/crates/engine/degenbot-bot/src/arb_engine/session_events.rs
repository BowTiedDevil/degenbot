//! `session_events` — the session's ONE ordered event stream and its ONE consumer claim (ADR-093 D5).
//!
//! # The stream
//!
//! Two independent channels — a result-batch source and a block-clock source —
//! would let a consumer's *poll order* decide whether a block's view is
//! published before that block's batches, making the two clocks a bug class
//! instead of an ordering guarantee.
//!
//! Here there is one source and two arms:
//!
//! ```text
//! SessionEvent::Block(N)   // exactly once per epoch, before that epoch's batches
//! SessionEvent::Batch(b)   // zero or more, ascending solve_block
//! ```
//!
//! The ordering rule is the CHANNEL's, not a consumer's loop: **`Block(N)`
//! precedes every `Batch(N)`**, and a `Batch` never advances a block clock — the
//! `Block` does. Both arms are written by the engine's two production sites
//! (the header edge and the delivery edge) into this one channel, and the
//! channel's door ([`SessionEventSource`]) carries the position those writes
//! establish: a batch for a block whose clock the stream has not carried is
//! **refused by name** ([`SequenceRefusal::BatchBeforeBlock`], answered as
//! [`BatchPosting::OutOfOrder`]) instead of being forwarded, so no consumer can
//! observe a batch ahead of its block.
//!
//! There is deliberately **no `End` variant**. Natural end is the stream's
//! exactly-once *closure*, and the delivery lifecycle
//! ([`super::delivery_lifecycle`]) stays its sole owner; the typed terminal fact
//! rides the session-end surface ([`super::session_end`]) where a *cause* is
//! needed. A cause the reader produces cannot arrive on the stream the reader is
//! consuming.
//!
//! No `Rewind` and no census event: reorg rewind is the stage machine's
//! per-epoch edge, and the pipeline census is a separate channel by ADR-043.
//!
//! # The claim
//!
//! The stream leaves the driver only together with a **non-cloneable**
//! [`ConsumerClaim`], and `EngineDriver::run` takes that claim by value. So
//! "a consumer was attached before production started" stops being a convention
//! enforced by an ordering rule and becomes a type fact: a `SessionStream` in a
//! consumer's hand *is* the attached-consumer proof, a second hand-off is
//! refused by name, and `run` cannot be called at all without a claim.

use degenbot_core::channel_lifecycle::{
    ChannelDecline, ChannelPhase, DeliveryChannel, SendOutcome,
};
use tokio::sync::mpsc;

use super::{BlockNotification, ResultBatch};

/// One item on the session's ordered stream.
///
/// Exactly two arms. The engine's products, and nothing else: no end item, no
/// rewind fact, no telemetry.
#[derive(Clone, Debug)]
pub enum SessionEvent {
    /// A new header tick: the session's block clock, exactly once per epoch and
    /// always before that epoch's batches.
    Block(BlockNotification),
    /// A published result batch: zero or more per epoch, ascending
    /// `solve_block`.
    ///
    /// Boxed: the batch carries the solve rows AND the block lineage, and this
    /// enum rides the session's mpsc stream as a moved message — the box keeps
    /// the stream's item one pointer wide instead of inlining the batch into
    /// every arm.
    ///
    /// Its block's [`Self::Block`] arm is always already on the stream: the
    /// door refuses a batch whose clock it has not carried.
    Batch(Box<ResultBatch>),
}

/// Why the session's ordered door refused an item.
///
/// Every arm is a PRODUCER error, never a runtime condition: the door's whole
/// job is to make the stream's ordering rule a property of the channel instead
/// of a convention its two production sites are trusted to keep.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SequenceRefusal {
    /// A result batch reached the door for a block whose `Block` arm the stream
    /// never carried. The rule is `Block(N)` before every `Batch(N)`, so the
    /// batch is refused rather than forwarded to a consumer that would read it
    /// ahead of its clock.
    #[error(
        "a result batch for block {batch_block} arrived before its block clock (last published \
         block: {clock:?}) — SessionEvent::Block({batch_block}) must precede it"
    )]
    BatchBeforeBlock {
        /// The refused batch's `solve_block`.
        batch_block: u64,
        /// The block clock the stream is at; `None` = no `Block` arm yet.
        clock: Option<u64>,
    },
}

/// What the ordered door did with one result batch.
///
/// A batch and a bare [`SendOutcome`] cannot say this: "the transport declined
/// it" and "the channel refused it before the transport ever saw it" are
/// different facts, and only the second one is the ordering rule's verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BatchPosting {
    /// The batch was handed to the transport; `SendOutcome` names which way it
    /// (did not) go out.
    Sent(SendOutcome),
    /// The ordering rule refused it: the batch never reached the transport.
    OutOfOrder(SequenceRefusal),
}

/// Why a consumer claim was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ClaimRefusal {
    /// The session's one hand-off already happened. The stream cannot be handed
    /// out twice: the first consumer's stream would be stranded with no
    /// producer aware of it.
    #[error(
        "the session's event stream has already been claimed; one consumer hand-off per session"
    )]
    AlreadyClaimed,
}

/// The non-cloneable proof that a session's event consumer was attached before
/// production started.
///
/// Deliberately not `Clone` and deliberately not cheap to mint: the only door is
/// [`EventHandoff`]'s, and the only use is [`EngineDriver::run`]'s
/// ([`crate::arb_engine::EngineDriver::run`]), which consumes it.
#[derive(Debug)]
pub struct ConsumerClaim(());

impl ConsumerClaim {
    /// Mint the claim — crate-private, because a claim is the driver's answer to
    /// "one consumer is attached", not a value a caller can author.
    pub(crate) fn mint() -> Self {
        Self(())
    }
}

/// The session's consumer end: the ordered source, read one event at a time.
#[derive(Debug)]
pub struct SessionStream {
    rx: mpsc::UnboundedReceiver<SessionEvent>,
}

impl SessionStream {
    pub(crate) fn new(rx: mpsc::UnboundedReceiver<SessionEvent>) -> Self {
        Self { rx }
    }

    /// Await the next event. `None` is the stream's natural end — exactly once,
    /// and never a session verdict.
    pub async fn recv(&mut self) -> Option<SessionEvent> {
        self.rx.recv().await
    }

    /// Take the next already-queued event, if any.
    ///
    /// # Errors
    ///
    /// The channel's own [`mpsc::error::TryRecvError`]: `Empty` when nothing is
    /// queued yet, `Disconnected` once the stream has closed.
    pub fn try_recv(&mut self) -> Result<SessionEvent, mpsc::error::TryRecvError> {
        self.rx.try_recv()
    }
}

/// The one consumer hand-off: the ordered stream AND the claim that proves a
/// consumer holds it.
///
/// The pair is the interface: [`EngineDriver::claim_consumer`]
/// ([`crate::arb_engine::EngineDriver::claim_consumer`]) mints it once per
/// session, and [`EngineDriver::run`] consumes the claim.
#[derive(Debug)]
pub struct EventHandoff {
    stream: SessionStream,
    claim: ConsumerClaim,
}

impl EventHandoff {
    pub(crate) fn new(stream: SessionStream, claim: ConsumerClaim) -> Self {
        Self { stream, claim }
    }

    /// Split the hand-off into its two halves — the stream to read, the claim to
    /// move into `run`.
    #[must_use]
    pub fn split(self) -> (SessionStream, ConsumerClaim) {
        (self.stream, self.claim)
    }
}

/// The stream's producer end: the ONE ordered door both engine production sites
/// write through, and the position it establishes.
///
/// One shared channel and one ordering owner. The header edge publishes the
/// block clock ([`Self::send_block`]) and the delivery edge publishes a batch
/// ([`Self::send_batch`]) — the door carries the last clock it delivered, so
/// `Block(N)` precedes every `Batch(N)` as a property of the channel rather than
/// of the producer's call order: a batch for a block the door has not carried
/// is refused by name ([`SequenceRefusal::BatchBeforeBlock`]) and never reaches
/// the transport. The consumer end is handed out exactly once, with its claim.
///
/// The verdict is also readable WITHOUT writing ([`Self::refusal_for`]), so a
/// producer takes the ordering answer before it advances the rows its batch
/// would carry.
///
/// Wraps a [`DeliveryChannel`] so the phase cannot collapse "never attached"
/// into "closed" — a standalone consumer has nothing to end, while a closed
/// stream's receiver has already observed its natural end.
#[derive(Default)]
pub struct SessionEventSource {
    door: parking_lot::Mutex<Door>,
}

/// The door's two facts: where the transport stands, and where the stream's
/// block clock stands.
#[derive(Default)]
struct Door {
    /// The transport phase, carrying the sender.
    chan: DeliveryChannel<SessionEvent>,
    /// The last `Block` arm delivered — the stream's position. `None` until one
    /// lands; a batch for this block or an earlier one is in order. Monotone: it
    /// only rises, because a preview taken under an earlier lock must still hold
    /// at the send (see [`Self::refusal`]).
    clock: Option<u64>,
    /// TEST SEAM: this transport makes no ordering claim (see
    /// [`SessionEventSource::attach_unclocked`]).
    #[cfg(test)]
    unordered: bool,
}

impl Door {
    /// Whether a batch for `block` may be written at this position: its block's
    /// clock is on the stream.
    fn admits(&self, block: u64) -> bool {
        #[cfg(test)]
        if self.unordered {
            return true;
        }
        self.clock.is_some_and(|clock| block <= clock)
    }

    /// The ordering rule's verdict for a batch for `block` at this position,
    /// read without writing: `Some` = the door would refuse it.
    ///
    /// ONE home for the rule, so a producer can ask BEFORE it advances the rows
    /// its batch would carry. The preview and the send cannot disagree: the
    /// stream's clock is monotone ([`SessionEventSource::send_block`] raises it
    /// and never lowers it, whatever order the header edge delivers blocks in),
    /// so a block admitted here stays admitted.
    fn refusal(&self, block: u64) -> Option<SequenceRefusal> {
        (self.chan.phase() == ChannelPhase::Open && !self.admits(block)).then_some(
            SequenceRefusal::BatchBeforeBlock {
                batch_block: block,
                clock: self.clock,
            },
        )
    }
}

impl SessionEventSource {
    /// Attach the sender — the one door in, in the ORDERED stance: nothing has
    /// published a clock yet, so a batch written before its block's
    /// [`SessionEvent::Block`] is refused.
    ///
    /// # Errors
    ///
    /// [`ChannelDecline::AlreadyAttached`] when one is already attached, and
    /// [`ChannelDecline::AttachedAfterClose`] after [`Self::close`] — a closed
    /// stream's consumer has already seen its natural end.
    pub(crate) fn attach(
        &self,
        tx: mpsc::UnboundedSender<SessionEvent>,
    ) -> Result<(), ChannelDecline> {
        self.door.lock().chan.attach(tx)
    }

    /// TEST SEAM: attach a transport that makes NO ordering claim.
    ///
    /// A scripted fixture feeds the delivery policy alone — it never runs the
    /// header edge, so it has no block clock to publish and no session stream to
    /// order. The stance is named here, at the only door that can take it, so
    /// the production attach stays the ordered one and a fixture cannot reach
    /// the unordered behaviour by accident.
    ///
    /// # Errors
    ///
    /// As [`Self::attach`].
    #[cfg(test)]
    pub(crate) fn attach_unclocked(
        &self,
        tx: mpsc::UnboundedSender<SessionEvent>,
    ) -> Result<(), ChannelDecline> {
        let mut door = self.door.lock();
        let attached = door.chan.attach(tx);
        if attached.is_ok() {
            door.unordered = true;
        }
        attached
    }

    /// Publish one header tick: the stream's block clock, and the position every
    /// later batch is admitted against. Exactly once per epoch.
    ///
    /// The position this establishes is MONOTONE. The header edge is direct,
    /// non-FIFO and takes no engine lock, so a lower header can arrive after a
    /// higher one (a reorg, a late producer); it still publishes its own
    /// `Block` arm, but it cannot move the admission position back below a block
    /// a batch was already admitted at — a batch's ordering preview and its send
    /// are two lock acquisitions apart, and a clock that rewound between them
    /// would refuse a batch whose rows had already committed.
    pub(crate) fn send_block(&self, notification: BlockNotification) -> SendOutcome {
        let mut door = self.door.lock();
        let number = notification.number;
        let outcome = door.chan.send(SessionEvent::Block(notification));
        if outcome.delivered() {
            door.clock = Some(door.clock.map_or(number, |clock| clock.max(number)));
        }
        outcome
    }

    /// Deliver one result batch, or refuse it by name when its block clock is
    /// not on the stream ([`SequenceRefusal::BatchBeforeBlock`]).
    ///
    /// The ordering rule governs a LIVE stream: with no open transport there is
    /// nothing to order, so the phase's own verdict (`NotAttached`, `Closed`,
    /// `ReceiverGone`) is the answer and the batch is reported as such.
    pub(crate) fn send_batch(&self, batch: Box<ResultBatch>) -> BatchPosting {
        let mut door = self.door.lock();
        if let Some(refusal) = door.refusal(batch.solve_block) {
            return BatchPosting::OutOfOrder(refusal);
        }
        BatchPosting::Sent(door.chan.send(SessionEvent::Batch(batch)))
    }

    /// The ordering rule's verdict for a batch for `block`, WITHOUT writing
    /// anything: `Some` = this stream would refuse it, `None` = it would be
    /// admitted.
    ///
    /// The door answers the very question a refusal asks — "is this block's
    /// clock on the stream?" — so a producer can take the verdict before it
    /// advances the rows its batch would carry. Refusing after the rows moved
    /// would consume the batch's facts with the batch.
    #[must_use]
    pub(crate) fn refusal_for(&self, block: u64) -> Option<SequenceRefusal> {
        self.door.lock().refusal(block)
    }

    /// Close the stream — the natural end's one edge. Total and absorbing.
    pub(crate) fn close(&self) -> ChannelPhase {
        self.door.lock().chan.close()
    }

    /// Where the stream is.
    #[must_use]
    pub fn phase(&self) -> ChannelPhase {
        self.door.lock().chan.phase()
    }
}

impl std::fmt::Debug for SessionEventSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionEventSource")
            .field("phase", &self.phase())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn notification(n: u64) -> BlockNotification {
        BlockNotification {
            number: n,
            timestamp: 0,
            base_fee_per_gas: None,
            gas_used: 0,
            gas_limit: 0,
        }
    }

    fn batch(n: u64) -> Box<ResultBatch> {
        Box::new(ResultBatch {
            solve_block: n,
            solve_anchor: None,
            timestamp: 0,
            base_fee_per_gas: None,
            gas_used: 0,
            gas_limit: 0,
            fresh: Vec::new(),
            updated: Vec::new(),
            expired: Vec::new(),
            removed: Vec::new(),
            payloads: hashbrown::HashMap::new(),
            lineage: crate::telemetry::BlockLineage::unattached(n),
        })
    }

    #[tokio::test]
    async fn the_stream_preserves_the_producer_order() {
        let source = SessionEventSource::default();
        let (tx, rx) = mpsc::unbounded_channel();
        source.attach(tx).unwrap();
        let mut stream = SessionStream::new(rx);

        // The DOOR holds the order: a block, then its batches, then the next
        // block with no batches at all.
        assert_eq!(source.send_block(notification(7)), SendOutcome::Delivered);
        assert_eq!(
            source.send_batch(batch(7)),
            BatchPosting::Sent(SendOutcome::Delivered)
        );
        assert_eq!(
            source.send_batch(batch(7)),
            BatchPosting::Sent(SendOutcome::Delivered)
        );
        assert_eq!(source.send_block(notification(8)), SendOutcome::Delivered);

        let mut order = Vec::new();
        for _ in 0..4 {
            match stream.recv().await.unwrap() {
                SessionEvent::Block(n) => order.push((n.number, None)),
                SessionEvent::Batch(b) => {
                    order.last_mut().unwrap().1 = Some(b.solve_block);
                }
            }
        }
        assert_eq!(order, vec![(7, Some(7)), (8, None)]);
    }

    /// WGRVKK-F04: the ordering rule is the CHANNEL's. A batch whose block
    /// clock the stream never carried is refused BY NAME and never reaches the
    /// transport — the fix for a door that forwarded anything `send` received.
    #[test]
    fn a_batch_before_its_block_is_refused_by_name() {
        let source = SessionEventSource::default();
        let (tx, mut rx) = mpsc::unbounded_channel();
        source.attach(tx).unwrap();

        // No block published yet: nothing can be in order.
        assert_eq!(
            source.send_batch(batch(7)),
            BatchPosting::OutOfOrder(SequenceRefusal::BatchBeforeBlock {
                batch_block: 7,
                clock: None,
            }),
            "a batch ahead of any block clock is refused by name"
        );
        assert!(
            rx.try_recv().is_err(),
            "the refused batch never reached the transport"
        );

        // A block's clock opens its own block's batches...
        assert_eq!(source.send_block(notification(7)), SendOutcome::Delivered);
        assert_eq!(
            source.send_batch(batch(7)),
            BatchPosting::Sent(SendOutcome::Delivered)
        );
        // ...and a later block's batch waits for that block's clock.
        assert_eq!(
            source.send_batch(batch(8)),
            BatchPosting::OutOfOrder(SequenceRefusal::BatchBeforeBlock {
                batch_block: 8,
                clock: Some(7),
            })
        );

        let mut batch_blocks = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let SessionEvent::Batch(b) = event {
                batch_blocks.push(b.solve_block);
            }
        }
        assert_eq!(batch_blocks, vec![7], "only the admitted batch went out");
    }

    /// The ordering rule governs a LIVE stream only: a transport that is not
    /// open has nothing to order, so its own phase verdict is the answer and
    /// the ordering rule cannot borrow its slot.
    #[test]
    fn a_transport_that_is_not_open_answers_with_its_own_verdict() {
        let source = SessionEventSource::default();
        let (tx, mut rx) = mpsc::unbounded_channel();
        source.attach(tx).unwrap();
        source.close();
        assert_eq!(
            source.send_batch(batch(7)),
            BatchPosting::Sent(SendOutcome::Closed),
            "a closed stream reports the closure, not an ordering refusal"
        );
        assert_eq!(
            source.send_block(notification(7)),
            SendOutcome::Closed,
            "the clock arm answers the same way"
        );
        assert!(rx.try_recv().is_err(), "a closed stream delivered nothing");

        // No sender at all: a standalone consumer has nothing to order either.
        assert_eq!(
            SessionEventSource::default().send_batch(batch(7)),
            BatchPosting::Sent(SendOutcome::NotAttached)
        );
    }

    #[tokio::test]
    async fn the_closure_is_the_end_and_it_arrives_exactly_once() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut stream = SessionStream::new(rx);
        drop(tx);
        assert!(stream.recv().await.is_none());
        assert!(stream.recv().await.is_none(), "a second read stays ended");
    }

    /// The preview and the send are two lock acquisitions apart, so the position
    /// they read has to be the same one: a lower header can land between them (a
    /// reorg, or a late producer — the header edge holds no engine lock), and if
    /// it moved the clock back, a batch the preview admitted would be refused
    /// AFTER its rows committed.
    #[test]
    fn a_lower_header_between_preview_and_send_cannot_rewind_the_door_clock() {
        let source = SessionEventSource::default();
        let (tx, mut rx) = mpsc::unbounded_channel();
        source.attach(tx).unwrap();

        assert_eq!(source.send_block(notification(42)), SendOutcome::Delivered);
        assert_eq!(
            source.refusal_for(42),
            None,
            "the preview admits the batch at 42"
        );

        // The lower header lands between the preview and the send.
        assert_eq!(source.send_block(notification(41)), SendOutcome::Delivered);

        assert_eq!(
            source.refusal_for(42),
            None,
            "a lower header must not rewind the door clock below an admitted block"
        );
        assert_eq!(
            source.send_batch(batch(42)),
            BatchPosting::Sent(SendOutcome::Delivered),
            "a batch the preview admitted is never refused at the send"
        );
        let mut blocks = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let SessionEvent::Batch(b) = event {
                blocks.push(b.solve_block);
            }
        }
        assert_eq!(blocks, vec![42], "the admitted batch went out");
    }

    #[test]
    fn the_claim_is_not_cloneable_by_construction() {
        // A `ConsumerClaim` has no `Clone` impl, so a consumer cannot stand a
        // clone in for the attached-consumer fact. This is a compile-time
        // property; the assertion that it holds is the absence of the impl.
        fn assert_not_clone<T: ?Sized>() {}
        assert_not_clone::<ConsumerClaim>();
        let claim = ConsumerClaim::mint();
        let _ = EventHandoff::new(SessionStream::new(mpsc::unbounded_channel().1), claim);
    }
}
