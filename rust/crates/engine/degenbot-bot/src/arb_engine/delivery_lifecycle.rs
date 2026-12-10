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

#[cfg(test)]
use super::session_events::SessionEvent;
use super::session_events::{BatchPosting, SequenceRefusal, SessionEventSource};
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

    /// The ordering door's verdict for a batch for `block`, taken WITHOUT
    /// staging or sending anything: `Some` = the stream would refuse it.
    ///
    /// The door's only input is the block a batch is stamped with, which a
    /// producer knows before it writes any row — so it asks FIRST, and a refusal
    /// then costs nothing: no row advanced, and the next publish re-derives the
    /// same diff once the block clock is on the stream.
    #[must_use]
    pub(crate) fn refusal(&self, block: u64) -> Option<SequenceRefusal> {
        self.source.refusal_for(block)
    }

    /// Attach the session-event sender for a SCRIPTED fixture (the crate's test
    /// construction seam: production attaches through
    /// `EngineStages::attach_session_events`, whose source is the one adopted
    /// here, in the ordered stance).
    ///
    /// The stance is the difference: a fixture drives the delivery policy with
    /// no header edge, so it publishes no block clock and the source's ordering
    /// door would refuse every batch. `attach_unclocked` names that seam
    /// instead of weakening the production door.
    ///
    /// # Errors
    ///
    /// [`ChannelDecline::AlreadyAttached`] when one is already attached, and
    /// [`ChannelDecline::AttachedAfterClose`] after [`Self::close`].
    #[cfg(test)]
    pub(crate) fn attach_unclocked(
        &mut self,
        tx: mpsc::UnboundedSender<SessionEvent>,
    ) -> Result<(), ChannelDecline> {
        self.source.attach_unclocked(tx)
    }

    /// Close the stream — THE end-of-stream contract (see the type doc).
    /// Called on pump death (`EngineStages::on_pump_ended`) and engine drop.
    /// Idempotent; a no-op when no sender was attached (standalone consumers
    /// have nothing to end).
    pub(crate) fn close(&mut self) -> ChannelPhase {
        self.source.close()
    }

    /// Send a result batch the publish behind it drained NO inline-payload store
    /// for — the transport-only route the crate-test emitter and this module's
    /// own fixtures take (the streamed entry's publish clears no store either).
    #[cfg(test)]
    pub(crate) fn send_batch(&self, batch: ResultBatch) -> BatchSend {
        self.send_batch_draining(batch, StoreResidue::default())
    }

    /// Send a result batch as the stream's `Batch` arm, reporting which way it
    /// did (or did not) go out AND naming the facts a batch that never landed was
    /// carrying. After [`Self::close`] this is [`BatchSend::Closed`], never a
    /// panic; a vanished receiver is [`BatchSend::ReceiverGone`] and latches the
    /// stream closed; a batch whose block clock the stream has not carried is
    /// [`BatchSend::OutOfOrder`] — the ordering door refused it before it reached
    /// the transport.
    ///
    /// `store_residue` is the store half of the same publish: the payload ids its
    /// drain destroys that this batch does not carry ([`StoreResidue`]). Only the
    /// terminal arms read it — a batch that landed is its own observation, so its
    /// publish has no loss to record.
    ///
    /// The report happens HERE, at the door: a closed stream is terminal and its
    /// removed facts are already marked announced on their rows, so a lost one
    /// has no second chance to be seen. An ordering refusal is the exception the
    /// report distinguishes: taken through [`Self::refusal`] it arrives BEFORE
    /// the rows moved, so the facts are HELD rather than lost.
    pub(crate) fn send_batch_draining(
        &self,
        batch: ResultBatch,
        store_residue: StoreResidue,
    ) -> BatchSend {
        let discarded = DiscardedBatch::of(&batch, store_residue);
        let held = HeldBatch::of(&batch);
        let outcome = match self.source.send_batch(Box::new(batch)) {
            BatchPosting::Sent(SendOutcome::Delivered) => BatchSend::Delivered,
            BatchPosting::Sent(SendOutcome::NotAttached) => BatchSend::NotAttached,
            BatchPosting::Sent(SendOutcome::Closed) => BatchSend::Closed(discarded),
            BatchPosting::Sent(SendOutcome::ReceiverGone) => BatchSend::ReceiverGone(discarded),
            BatchPosting::OutOfOrder(refusal) => BatchSend::OutOfOrder { held, refusal },
        };
        outcome.report();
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
///
/// The whole drain is reported, not just the batch: the publish that spends the
/// store clears ALL of it, so the terminal record also names the payload ids the
/// batch did not carry ([`DiscardedBatch::store_residue`]).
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
    /// The stream's ordering door refused the batch: its block clock was never
    /// published, so `SessionEvent::Block(batch.solve_block)` never preceded it.
    /// The batch never reached the transport — a producer defect, named rather
    /// than forwarded to a consumer that would read it ahead of its clock.
    ///
    /// A producer that asks the door first ([`DeliveryLifecycle::refusal`]) is
    /// refused BEFORE it stages, so the facts below are HELD for the next
    /// publish and the refusal is not a loss.
    OutOfOrder {
        /// The facts the refused attempt was carrying, still eligible.
        held: HeldBatch,
        /// Which ordering rule it broke, by name.
        refusal: SequenceRefusal,
    },
}

impl BatchSend {
    /// The delivery facts the transport discarded, when it carried nothing.
    /// `NotAttached` is `None` — a standalone consumer is not a loss, and
    /// `OutOfOrder` holds its facts instead of discarding them. The report reads
    /// the arm directly, so no production caller needs this accessor.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn discarded(&self) -> Option<&DiscardedBatch> {
        match self {
            Self::Delivered | Self::NotAttached | Self::OutOfOrder { .. } => None,
            Self::Closed(discarded) | Self::ReceiverGone(discarded) => Some(discarded),
        }
    }

    /// What this arm did to the payload store its batch was drawn from — the ONE
    /// payload-ownership rule per arm, read by the publisher's drain.
    ///
    /// A batch that reached the driver spent the store: the payloads it carried
    /// left with it, and a TERMINAL discard (`Closed`/`ReceiverGone`) destroyed
    /// the ones its [`DiscardedBatch`] names — the batch's own map AND the store
    /// residue the same drain takes with it. `NotAttached` spends it too — a
    /// standalone consumer has nobody to lose payloads for. The ordering door's
    /// refusal staged nothing, so the store is still the held publish's.
    pub(crate) fn payload_store(&self) -> PayloadStore {
        match self {
            // Every arm that reached the transport — or had nobody to reach —
            // spends the store: a shipped payload left with its batch, and a
            // terminal discard's payloads are the ones its record names.
            Self::Delivered | Self::NotAttached | Self::Closed(_) | Self::ReceiverGone(_) => {
                PayloadStore::Spent
            }
            Self::OutOfOrder { .. } => PayloadStore::Held,
        }
    }

    /// The ordering door's refusal of a publish that has not staged anything:
    /// the batch's facts are held, not lost.
    pub(crate) fn refused_before_staging(batch: &ResultBatch, refusal: SequenceRefusal) -> Self {
        Self::OutOfOrder {
            held: HeldBatch::of(batch),
            refusal,
        }
    }

    /// Name the delivery facts this send could not carry — one line per outcome
    /// that has any, so a loss and a hold are equally observable.
    pub(crate) fn report(&self) {
        match self {
            Self::Closed(discarded) | Self::ReceiverGone(discarded) => discarded.report(),
            Self::OutOfOrder { held, refusal } => held.report(*refusal),
            Self::Delivered | Self::NotAttached => {}
        }
    }
}

/// What one send did to the inline-sim payload store its batch was drawn from
/// ([`BatchSend::payload_store`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayloadStore {
    /// The publish spent the store: its payloads left with the batch, or — on a
    /// terminal arm — were destroyed and named by the discard record.
    Spent,
    /// The publish never reached the transport, so the store is still the held
    /// batch's to ship on the retry.
    Held,
}

/// The inline-payload store entries one publish's drain destroys WITHOUT the
/// batch carrying them, by id (sorted, deduplicated).
///
/// The drain is the PUBLISH's, not the batch's: a spent store
/// ([`BatchSend::payload_store`]) clears the engine's whole payload store, so a
/// terminal discard destroys more than the batch's own `payloads` map — a payload
/// staged for a path this publish never admitted goes with the same act, and no
/// row promised it. The publisher hands that residue to the door so the discard
/// record names the WHOLE loss ([`DiscardedBatch::store_residue`]); a record that
/// named only the batch would report part of a destroyed fact as if it were all
/// of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StoreResidue {
    /// Path ids whose inline-sim payload the drain destroys, sorted.
    pub(crate) ids: Vec<u64>,
}

impl StoreResidue {
    /// The residue over `ids`, sorted and deduplicated so the record names the
    /// destroyed set identically however the caller enumerated it.
    pub(crate) fn new(ids: impl IntoIterator<Item = u64>) -> Self {
        let mut ids: Vec<u64> = ids.into_iter().collect();
        ids.sort_unstable();
        ids.dedup();
        Self { ids }
    }
}

/// The terminal delivery facts one discarded batch carried, by id.
///
/// The batch's halves are read from the batch the door lost — its own `removed`
/// and `payloads` maps — so what the report names and what the send carried
/// cannot disagree. The store half is the publisher's, because only the publish
/// knows the store its drain emptied.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DiscardedBatch {
    /// Path ids whose deregistration this batch would have announced. The row is
    /// already announced locally, so losing this batch loses the fact itself.
    pub(crate) removed: Vec<u64>,
    /// Path ids whose inline-sim payload this batch would have shipped, sorted.
    ///
    /// A payload is this block's resolved calldata for one candidate: the
    /// publisher stages it in the engine's payload store, which the publish
    /// drains, so a discard that did not name them would destroy the evidence
    /// and its only record in the same act.
    pub(crate) payloads: Vec<u64>,
    /// The store entries the SAME drain destroyed that this batch did not carry
    /// ([`StoreResidue`]): payloads staged for paths this publish never admitted.
    ///
    /// They are terminal in the same sense as `payloads` — the drain empties the
    /// store, so no later publish can re-derive one — and they are the half the
    /// batch cannot name, which is what makes the residue the record's.
    pub(crate) store_residue: StoreResidue,
}

impl DiscardedBatch {
    fn of(batch: &ResultBatch, store_residue: StoreResidue) -> Self {
        let mut payloads: Vec<u64> = batch.payloads.keys().copied().collect();
        payloads.sort_unstable();
        Self {
            removed: batch.removed.clone(),
            payloads,
            store_residue,
        }
    }

    /// Name a discarded batch's terminal facts at the door. After a close there
    /// is no later publish that can repeat them, so this line is the fact's only
    /// remaining observation — including the payloads, both the ones the batch
    /// carried and the store residue the same drain destroyed, which the
    /// publish's drain leaves nowhere else to be seen.
    fn report(&self) {
        if self.removed.is_empty() && self.payloads.is_empty() && self.store_residue.ids.is_empty()
        {
            return;
        }
        op_warn!(
            domain = solver,
            removed = ?self.removed,
            payloads = ?self.payloads,
            store_residue = ?self.store_residue.ids,
            "delivery: batch discarded on a closed channel — {} removed fact(s), {} inline payload(s) and {} store residue payload(s) went with it",
            self.removed.len(),
            self.payloads.len(),
            self.store_residue.ids.len(),
        );
    }
}

/// The delivery facts one publish was carrying when the ordering door refused
/// it, by id — the report of an attempt that lost NOTHING.
///
/// The refusal is taken before the publisher advances its rows, so each fact
/// below still reads exactly as it did and the next publish at (or past) the
/// refused block re-derives the same entries. The ids ride the outcome anyway:
/// "held" is only observable if the hold names what it holds, and the rows alone
/// cannot distinguish a refused publish from one that never ran.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct HeldBatch {
    /// Paths whose figures the refused publish would have shipped as `fresh`.
    pub(crate) fresh: Vec<u64>,
    /// Paths whose changed figures it would have shipped as `updated`.
    pub(crate) updated: Vec<u64>,
    /// Published rows the block would have dropped as `expired`.
    pub(crate) expired: Vec<u64>,
    /// Removal facts it would have announced; the row's `announced` is still
    /// `false`, so the announcing publish is still owed.
    pub(crate) removed: Vec<u64>,
}

impl HeldBatch {
    fn of(batch: &ResultBatch) -> Self {
        Self {
            fresh: batch.fresh.iter().map(|(id, _)| *id).collect(),
            updated: batch.updated.iter().map(|(id, _)| *id).collect(),
            expired: batch.expired.clone(),
            removed: batch.removed.clone(),
        }
    }

    fn is_empty(&self) -> bool {
        self.fresh.is_empty()
            && self.updated.is_empty()
            && self.expired.is_empty()
            && self.removed.is_empty()
    }

    /// Name the held facts at the door. Nothing was written, so no later batch
    /// repeats them by accident — this line and the outcome are the refusal's
    /// whole report.
    fn report(&self, refusal: SequenceRefusal) {
        if self.is_empty() {
            return;
        }
        op_warn!(
            domain = solver,
            refusal = %refusal,
            fresh = ?self.fresh,
            updated = ?self.updated,
            expired = ?self.expired,
            removed = ?self.removed,
            "delivery: the ordering door refused a publish — {} candidate(s) and {} row fact(s)              held, no row advanced",
            self.fresh.len() + self.updated.len(),
            self.expired.len() + self.removed.len(),
        );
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
        lc.attach_unclocked(tx).expect("a fresh lifecycle attaches");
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
        lc.attach_unclocked(tx).expect("a fresh lifecycle attaches");
        lc.close();
        assert_eq!(
            lc.send_batch(batch()),
            BatchSend::Closed(DiscardedBatch {
                removed: Vec::new(),
                payloads: Vec::new(),
                store_residue: StoreResidue::default(),
            })
        );
    }

    /// The publisher's drain empties the WHOLE payload store, so a terminal
    /// record that named only its own batch would report part of the loss. The
    /// store half rides the send because only the publish knows it.
    #[test]
    fn a_terminal_send_names_the_store_residue_its_publish_drained() {
        let (tx, rx) = chan();
        let mut lc = DeliveryLifecycle::default();
        lc.attach_unclocked(tx).expect("a fresh lifecycle attaches");
        drop(rx);
        assert_eq!(
            lc.send_batch_draining(batch(), StoreResidue::new([13, 11, 11])),
            BatchSend::ReceiverGone(DiscardedBatch {
                removed: Vec::new(),
                payloads: Vec::new(),
                store_residue: StoreResidue { ids: vec![11, 13] },
            }),
            "the record carries the residue its publish's drain destroys, sorted"
        );
    }

    #[test]
    fn send_batch_delivers_the_batch_arm_when_open() {
        let (tx, mut rx) = chan();
        let mut lc = DeliveryLifecycle::default();
        lc.attach_unclocked(tx).expect("a fresh lifecycle attaches");
        assert_eq!(lc.send_batch(batch()), BatchSend::Delivered);
        let delivered = rx.try_recv().expect("one event delivered");
        assert!(
            matches!(&delivered, SessionEvent::Batch(batch) if batch.solve_block == 1),
            "the delivery edge writes the Batch arm: {delivered:?}"
        );
    }

    /// WGRVKK-F04: the door an engine actually uses is the ORDERED one. A batch
    /// published before its block clock never reaches the transport, and its
    /// facts ride the ordering verdict out.
    ///
    /// WGRVKK-F08: the verdict is also readable WITHOUT writing, which is what
    /// lets a producer refuse before it advances a row — and the preview and the
    /// send are the same rule, so they cannot disagree.
    #[test]
    fn an_unclocked_batch_is_refused_by_the_ordering_door() {
        let source = Arc::new(SessionEventSource::default());
        let (tx, mut rx) = chan();
        source.attach(tx).expect("the ordered door attaches");
        let lc = DeliveryLifecycle {
            source: Arc::clone(&source),
        };
        let refusal = SequenceRefusal::BatchBeforeBlock {
            batch_block: 1,
            clock: None,
        };
        assert_eq!(
            lc.refusal(1),
            Some(refusal),
            "the door answers its verdict before anything is staged or sent"
        );
        assert_eq!(
            lc.send_batch(batch()),
            BatchSend::OutOfOrder {
                held: HeldBatch::default(),
                refusal,
            },
            "the same rule, then taken by the send"
        );
        assert!(
            rx.try_recv().is_err(),
            "the refused batch never reached the stream"
        );
        // The block's clock is what admits its batches.
        assert_eq!(
            source.send_block(crate::arb_engine::BlockNotification {
                number: 1,
                timestamp: 0,
                base_fee_per_gas: Some(0),
                gas_used: 0,
                gas_limit: 0,
            }),
            SendOutcome::Delivered
        );
        assert_eq!(
            lc.refusal(1),
            None,
            "the published clock admits its own block's batches"
        );
        assert_eq!(
            lc.refusal(2),
            Some(SequenceRefusal::BatchBeforeBlock {
                batch_block: 2,
                clock: Some(1),
            }),
            "a LATER block still waits for its own clock"
        );
        assert_eq!(lc.send_batch(batch()), BatchSend::Delivered);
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
        lc.attach_unclocked(tx).expect("a fresh lifecycle attaches");
        drop(rx);
        assert_eq!(
            lc.send_batch(batch()),
            BatchSend::ReceiverGone(DiscardedBatch {
                removed: Vec::new(),
                payloads: Vec::new(),
                store_residue: StoreResidue::default(),
            })
        );
        assert_eq!(
            lc.send_batch(batch()),
            BatchSend::Closed(DiscardedBatch {
                removed: Vec::new(),
                payloads: Vec::new(),
                store_residue: StoreResidue::default(),
            }),
            "a vanished receiver latches the stream closed"
        );
    }

    #[test]
    fn attach_after_close_is_declined() {
        let (tx, _rx) = chan();
        let (tx2, _rx2) = chan();
        let mut lc = DeliveryLifecycle::default();
        lc.attach_unclocked(tx).expect("a fresh lifecycle attaches");
        lc.close();
        assert_eq!(
            lc.attach_unclocked(tx2),
            Err(ChannelDecline::AttachedAfterClose)
        );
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
