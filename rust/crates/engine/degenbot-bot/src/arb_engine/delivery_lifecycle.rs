//! `DeliveryLifecycle` — the engine-side delivery channel's open/send/close
//! and the end-of-stream contract.
//!
//! The contract this module owns: **receivers observe a natural stream end
//! exactly once, on pump death or engine drop.** It has ONE home and one test
//! suite here.
//!
//! # Why the transport is the session's ORDERED source (ADR-093 D5)
//!
//! A result batch is one arm of the session's ordered event stream
//! ([`SessionEvent::Batch`](super::session_events::SessionEvent)); the header
//! tick is the other. Both are written into ONE source
//! ([`SessionEventSource`]) by the engine's two production sites, so
//! `Block(N)` precedes every `Batch(N)` by the producer's call order rather
//! than by a consumer's poll order. This module keeps the *end-of-stream*
//! contract for that one stream: it is the sole closer, and closing it once is
//! what makes the natural end a single observation.
//!
//! The channel's lifecycle is [`SessionEventSource`]'s — see
//! [`degenbot_core::channel_lifecycle`] for why the phase carries the sender
//! instead of the sender living in an `Option`. [`SendOutcome`] replaces the
//! former `bool`, which collapsed "never attached", "closed" and "the receiver
//! is gone" into a single `false`.

use std::sync::Arc;

use super::session_events::{SessionEvent, SessionEventSource};
use super::ResultBatch;
#[cfg(test)]
use degenbot_core::channel_lifecycle::ChannelDecline;
use degenbot_core::channel_lifecycle::{ChannelPhase, SendOutcome};
use degenbot_core::op_warn;
#[cfg(test)]
use tokio::sync::mpsc;

/// The engine-side delivery channel's open/send/close — ONE home for the
/// end-of-stream contract:
///
/// > **Receivers observe a natural stream end exactly once, on pump death or
/// > engine drop.**
///
/// As a five-hop relay across two languages with default-no-op links, a missed
/// link is invisible at the source and fatal at the Python consumer (the engine
/// owns the senders and outlives the pump task, so the streams neither deliver
/// nor end). This module and its one test suite are the contract's home;
/// [`DeliveryPolicy`]
/// (super) owns the *policy* half — what is worth sending — and holds one
/// instance of this type for the *transport* half.
///
/// The Python-facing semantics of [`Self::close`]: each receiver's
/// `__anext__` raises `StopAsyncIteration` exactly once (the runner cockpit's
/// `consume_result_batches` converts a natural end into a loud
/// `RuntimeError`; explicit stop/cancellation unaffected).
///
/// [`DeliveryPolicy`]: super::delivery_policy::DeliveryPolicy
#[derive(Default)]
pub(crate) struct DeliveryLifecycle {
    /// The session's one ordered source. Shared with the engine's header site
    /// (through [`super::engine_stages::EngineStages`]), so the two production
    /// arms cannot write to different channels. Detached = standalone/no-pyo3
    /// consumer (sends report [`SendOutcome::NotAttached`]).
    source: Arc<SessionEventSource>,
}

// The block clock is NOT a channel of its own: the session's ordered stream
// carries one `Block` arm per accepted header, written at the header producer
// site beside the batches (ADR-093 D5), so the two arms cannot disagree.

impl DeliveryLifecycle {
    /// The session's one ordered source, as a shared handle.
    ///
    /// The engine's delivery lifecycle OWNS the source (it is created with the
    /// engine and closed by this module), and the stage surface's header edge
    /// writes the SAME one — so both production arms land on one ordered stream.
    /// A second stage surface over the same engine shares it rather than
    /// replacing it, which is what keeps one engine one stream.
    pub(crate) fn source_handle(&self) -> Arc<SessionEventSource> {
        Arc::clone(&self.source)
    }

    /// Attach the session-event sender (the crate's test construction seam:
    /// production attaches through `EngineStages::attach_session_events`, whose
    /// source is the one adopted here).
    ///
    /// # Errors
    ///
    /// [`ChannelDecline::AlreadyAttached`] when one is already attached, and
    /// [`ChannelDecline::AttachedAfterClose`] after [`Self::close`].
    #[cfg(test)]
    pub(crate) fn attach(
        &mut self,
        tx: mpsc::UnboundedSender<SessionEvent>,
    ) -> Result<(), ChannelDecline> {
        self.source.attach(tx)
    }

    /// Close the stream — THE end-of-stream contract (see the type doc).
    /// Called on pump death (`EngineStages::on_pump_ended`) and engine drop.
    /// Idempotent; a no-op when no sender was attached (standalone consumers
    /// have nothing to end).
    pub(crate) fn close(&mut self) -> ChannelPhase {
        self.source.close()
    }

    /// Send a result batch as the stream's `Batch` arm, reporting which way it
    /// did (or did not) go out AND naming the terminal facts a discarded batch
    /// carried. After [`Self::close`] this is [`BatchSend::Closed`], never a
    /// panic; a vanished receiver is [`BatchSend::ReceiverGone`] and latches the
    /// stream closed.
    ///
    /// The report happens HERE, at the door: the batch is gone with the closed
    /// stream, and its removed facts are already marked announced on their rows,
    /// so a lost one has no second chance to be seen.
    pub(crate) fn send_batch(&self, batch: ResultBatch) -> BatchSend {
        let discarded = DiscardedBatch::of(&batch);
        let outcome = match self.source.send(SessionEvent::Batch(Box::new(batch))) {
            SendOutcome::Delivered => BatchSend::Delivered,
            SendOutcome::NotAttached => BatchSend::NotAttached,
            SendOutcome::Closed => BatchSend::Closed(discarded),
            SendOutcome::ReceiverGone => BatchSend::ReceiverGone(discarded),
        };
        if let Some(discarded) = outcome.discarded() {
            discarded.report();
        }
        outcome
    }
}

/// What one batch send produced, naming the delivery facts the transport could
/// not carry.
///
/// A closed channel is TERMINAL — [`DeliveryLifecycle::close`] is absorbing and
/// the end-of-stream contract means no reader exists behind it — so a batch that
/// meets it is discarded with it. This type is the REPORT of that loss, not a
/// queue for it: the removed ids ride the outcome because they are the batch's
/// exactly-once terminal facts (the row is already `Removed { announced: true }`,
/// so no later publish repeats them); every other arm is re-derivable from the
/// result store on the next publish.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BatchSend {
    /// The batch reached the driver.
    Delivered,
    /// No reader was ever attached (a standalone consumer). Nothing was lost:
    /// there is nobody to lose it for, and the diff's rows advance as ever.
    NotAttached,
    /// The end-of-stream contract already closed the channel.
    Closed(DiscardedBatch),
    /// The receiver vanished; the stream latched closed.
    ReceiverGone(DiscardedBatch),
}

impl BatchSend {
    /// The delivery facts the transport discarded, when it carried nothing.
    /// `NotAttached` is `None` — a standalone consumer is not a loss.
    #[must_use]
    pub(crate) fn discarded(&self) -> Option<&DiscardedBatch> {
        match self {
            Self::Delivered | Self::NotAttached => None,
            Self::Closed(discarded) | Self::ReceiverGone(discarded) => Some(discarded),
        }
    }
}

/// The terminal delivery facts one discarded batch carried, by id.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DiscardedBatch {
    /// Path ids whose deregistration this batch would have announced. The row is
    /// already announced locally, so losing this batch loses the fact itself.
    pub(crate) removed: Vec<u64>,
}

impl DiscardedBatch {
    fn of(batch: &ResultBatch) -> Self {
        Self {
            removed: batch.removed.clone(),
        }
    }

    /// Name a discarded batch's terminal facts at the door. After a close there
    /// is no later publish that can repeat them, so this line is the fact's only
    /// remaining observation.
    fn report(&self) {
        if !self.removed.is_empty() {
            op_warn!(
                domain = solver,
                removed = ?self.removed,
                "delivery: batch discarded on a closed channel — {} removed fact(s) went with it",
                self.removed.len(),
            );
        }
    }
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod tests {
    use super::*;
    use hashbrown::HashMap;

    fn batch() -> ResultBatch {
        ResultBatch {
            solve_block: 1,
            solve_anchor: None,
            timestamp: 0,
            base_fee_per_gas: Some(0),
            gas_used: 0,
            gas_limit: 0,
            fresh: Vec::new(),
            updated: Vec::new(),
            expired: Vec::new(),
            removed: Vec::new(),
            payloads: HashMap::new(),
            lineage: crate::telemetry::BlockLineage::unattached(1),
        }
    }

    fn chan() -> (
        mpsc::UnboundedSender<SessionEvent>,
        mpsc::UnboundedReceiver<SessionEvent>,
    ) {
        mpsc::unbounded_channel()
    }

    #[test]
    fn close_ends_the_stream_exactly_once() {
        let (tx, mut rx) = chan();
        let mut lc = DeliveryLifecycle::default();
        lc.attach(tx).expect("a fresh lifecycle attaches");
        lc.close();
        assert!(
            rx.try_recv().is_err(),
            "the stream's receiver must observe end-of-stream"
        );
        assert_eq!(lc.close(), ChannelPhase::Closed, "closed is absorbing");
    }

    #[test]
    fn close_without_a_sender_is_a_no_op() {
        let mut lc = DeliveryLifecycle::default();
        assert_eq!(lc.close(), ChannelPhase::Closed);
    }

    #[test]
    fn send_after_close_reports_closed_rather_than_a_bare_false() {
        let (tx, _rx) = chan();
        let mut lc = DeliveryLifecycle::default();
        lc.attach(tx).expect("a fresh lifecycle attaches");
        lc.close();
        assert_eq!(
            lc.send_batch(batch()),
            BatchSend::Closed(DiscardedBatch {
                removed: Vec::new()
            })
        );
    }

    #[test]
    fn send_batch_delivers_the_batch_arm_when_open() {
        let (tx, mut rx) = chan();
        let mut lc = DeliveryLifecycle::default();
        lc.attach(tx).expect("a fresh lifecycle attaches");
        assert_eq!(lc.send_batch(batch()), BatchSend::Delivered);
        let delivered = rx.try_recv().expect("one event delivered");
        assert!(
            matches!(&delivered, SessionEvent::Batch(batch) if batch.solve_block == 1),
            "the delivery edge writes the Batch arm: {delivered:?}"
        );
    }

    #[test]
    fn send_without_a_sender_reports_not_attached() {
        let lc = DeliveryLifecycle::default();
        assert_eq!(lc.send_batch(batch()), BatchSend::NotAttached);
    }

    #[test]
    fn a_vanished_receiver_reports_receiver_gone_and_latches_closed() {
        let (tx, rx) = chan();
        let mut lc = DeliveryLifecycle::default();
        lc.attach(tx).expect("a fresh lifecycle attaches");
        drop(rx);
        assert_eq!(
            lc.send_batch(batch()),
            BatchSend::ReceiverGone(DiscardedBatch {
                removed: Vec::new()
            })
        );
        assert_eq!(
            lc.send_batch(batch()),
            BatchSend::Closed(DiscardedBatch {
                removed: Vec::new()
            }),
            "a vanished receiver latches the stream closed"
        );
    }

    #[test]
    fn attach_after_close_is_declined() {
        let (tx, _rx) = chan();
        let (tx2, _rx2) = chan();
        let mut lc = DeliveryLifecycle::default();
        lc.attach(tx).expect("a fresh lifecycle attaches");
        lc.close();
        assert_eq!(lc.attach(tx2), Err(ChannelDecline::AttachedAfterClose));
    }

    #[test]
    fn the_source_handle_is_the_one_this_lifecycle_closes() {
        // The engine's header site writes the SAME source; closing here must
        // be the one closure the consumer observes, whichever site closed it.
        let source = DeliveryLifecycle::default().source_handle();
        let (tx, mut rx) = chan();
        source.attach(tx).expect("a fresh source attaches");
        let mut lc = DeliveryLifecycle {
            source: Arc::clone(&source),
        };
        lc.close();
        assert!(rx.try_recv().is_err(), "the shared source closed");
        assert_eq!(source.phase(), ChannelPhase::Closed);
    }
}
