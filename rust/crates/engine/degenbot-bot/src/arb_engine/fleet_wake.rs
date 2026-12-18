//! Fleet host waker fan-out — the degenbot-bot side of the
//! `PostureEdge` hint.
//!
//! The ONE posture owner (`degenbot_workers::posture::process_owner()`) publishes
//! an edge on a real (non-`Held`) transition. The owner lives in
//! `degenbot-workers` and cannot know about host channels (layering), so the
//! BOT-side feeder sites wake the hosts: the block-pump throttle feed and
//! every typed-cause feeder call [`wake_hosts`] on a non-`Held` change.
//! There is NO owner-side sender registry (a workshop non-goal) and NO new
//! thread — this IS the block-pump-fed waker.
//!
//! The hint is UNTRUSTED: a `PostureEdge` carries no posture value — the
//! receiving host re-reads the live owner in the pump that follows. A
//! spurious, lost, or coalesced hint is therefore benign, and the backstop
//! tick (T2) keeps the hint from ever being a precondition of progress.
use crate::arb_engine::seat_host::HostMsg;
use degenbot_workers::posture::{CordonCause, PostureOwner, ThrottleSample};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, OnceLock};
/// The registered host wake senders, keyed by token.
type WakerTable = Mutex<Vec<(u64, mpsc::Sender<HostMsg>)>>;
static WAKERS: OnceLock<WakerTable> = OnceLock::new();
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
fn wakers() -> &'static WakerTable {
    WAKERS.get_or_init(|| Mutex::new(Vec::new()))
}
/// Register a host's wake sender; returns the token [`deregister`] needs.
/// The sender is CLONED — the host keeps owning its original.
pub(crate) fn register(tx: &mpsc::Sender<HostMsg>) -> u64 {
    let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    wakers().lock().push((token, tx.clone()));
    token
}
/// Deregister a retired host (its channel is about to close).
pub(crate) fn deregister(token: u64) {
    wakers().lock().retain(|(t, _)| *t != token);
}
/// Wake every live host with an untrusted `PostureEdge` hint. Called by
/// every bot-side owner feeder on a non-`Held` transition. A disconnected
/// receiver is pruned (host retired).
pub fn wake_hosts() {
    let mut wakers = wakers().lock();
    wakers.retain(|(_, tx)| tx.send(HostMsg::PostureEdge).is_ok());
}
/// Feed ONE throttle-poll delta to the ONE process-level posture owner and
/// wake the fleet hosts on a real (non-`Held`) transition. This is the ONLY
/// bot-side throttle feeder: the pairing is mechanical, pinned by
/// `the_feeder_wakes_the_hosts_on_a_real_transition_and_stays_silent_on_held`.
pub fn feed_throttle(now_ms: u64, sample: ThrottleSample) {
    degenbot_workers::posture::process_owner().feed_throttle(now_ms, sample, wake_hosts);
}

/// A feed from a site that owns NO fleet hosts (a hermetic fixture): the wake is
/// genuinely unnecessary there, and naming it at the call site says so instead of
/// an anonymous discard.
#[cfg(test)]
pub(crate) fn no_hosts_to_wake() {}
/// [`feed_throttle`]'s typed-cause twin against a caller-supplied owner
/// (`None` selects the process owner). Pairs the feed with the wake so a new
/// cause site cannot forget the `PostureEdge`.
pub fn feed_cause(owner: Option<&PostureOwner>, cause: CordonCause) {
    let owner = match owner {
        Some(owner) => owner,
        None => degenbot_workers::posture::process_owner(),
    };
    owner.feed_cause(cause, wake_hosts);
}
#[cfg(test)]
mod tests {
    use super::{deregister, feed_cause, register, wake_hosts, wakers};
    use crate::arb_engine::seat_host::HostMsg;
    use degenbot_workers::posture::{CordonCause, PostureOwner, PosturePolicy};
    use std::sync::mpsc;
    /// The wake pairing is a BEHAVIOUR, not a source-text scan: the feeder fans
    /// the untrusted edge out on a real transition and stays silent on `Held`,
    /// so a feed that lost its wake fails here — in every build, on behaviour.
    #[test]
    fn the_feeder_wakes_the_hosts_on_a_real_transition_and_stays_silent_on_held() {
        let owner = PostureOwner::new(PosturePolicy::doc_defaults());
        let (tx, rx) = mpsc::channel();
        let token = register(&tx);

        // A lane death is a real transition out of Nominal: the fleet hears it.
        feed_cause(Some(&owner), CordonCause::LaneDeath);
        assert!(
            matches!(rx.try_recv(), Ok(HostMsg::PostureEdge)),
            "a real posture transition must wake every registered host"
        );

        // The same cause again is `Held`: no transition, no wake.
        feed_cause(Some(&owner), CordonCause::LaneDeath);
        assert!(
            rx.try_recv().is_err(),
            "a held posture tick must not wake the fleet"
        );

        deregister(token);
    }
    #[test]
    fn a_retune_wake_pairs_the_policy_swap_with_the_host_hint() {
        use degenbot_workers::posture::PosturePolicyPatch;

        let owner = PostureOwner::new(PosturePolicy::doc_defaults());
        let (tx, rx) = mpsc::channel();
        let token = register(&tx);
        let effective = owner.policy().patched_with(PosturePolicyPatch {
            duty_percent: Some(5.0),
            ..PosturePolicyPatch::default()
        });

        owner.retune(effective, wake_hosts);
        assert!(
            matches!(rx.try_recv(), Ok(HostMsg::PostureEdge)),
            "retuning the live policy must wake every registered host"
        );
        deregister(token);
    }

    #[test]
    fn wake_fans_out_to_registered_hosts_and_prunes_retired_ones() {
        let (tx_a, rx_a) = mpsc::channel();
        let (tx_b, rx_b) = mpsc::channel();
        let ta = register(&tx_a);
        let tb = register(&tx_b);
        wake_hosts();
        assert!(matches!(rx_a.try_recv(), Ok(HostMsg::PostureEdge)));
        assert!(matches!(rx_b.try_recv(), Ok(HostMsg::PostureEdge)));
        deregister(ta);
        wake_hosts();
        assert!(
            rx_a.try_recv().is_err(),
            "a deregistered host must not be woken"
        );
        assert!(matches!(rx_b.try_recv(), Ok(HostMsg::PostureEdge)));
        // A dropped receiver is pruned by the next wake (no panic), and the
        // dead token disappears from the table.
        drop(rx_b);
        wake_hosts();
        assert!(
            !wakers().lock().iter().any(|(t, _)| *t == tb),
            "the dead sender was pruned"
        );
        deregister(tb);
    }
}
