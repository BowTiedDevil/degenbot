//! `SubmittedTx` + `monitor_pending_transaction` — the pending-tx
//! confirmation/expiry lifecycle.
//!
//! A typed pending-tx coordination view with an async loop that waits on real
//! head events and probes `get_transaction_receipt` once per event. On receipt
//! (`confirmed`) the monitor releases the tx's pools via
//! [`Dispatcher::release_tx`]; after `blocks_before_nonce_expires` blocks
//! without inclusion (expiry fires on `blocks_waited >
//! blocks_before_nonce_expires`) it releases the pools and returns `Expired`.
//! Nonce lifecycle — land, release, tombstone — belongs to the `NonceAuthority`:
//! the owning lane lands a confirmed broadcast at the next head and releases
//! an expired one through the authority's expiry entry point.
//!
//! # Dispatcher sharing
//!
//! [`Dispatcher`] holds its pool/task coordination state behind
//! `&mut self` methods; the monitor shares it across tokio tasks via the
//! standard `Arc<Mutex<Dispatcher>>`. The monitor:
//! - waits on the head-event broadcast [`Dispatcher::block_events`] (a
//!   `tokio::sync::watch<u64>` fed by [`Dispatcher::advance_block`]) so the
//!   loop is event-driven, not a fixed-interval sleep. The `watch` channel
//!   never loses a head: a height change between the receipt/expiry checks
//!   and the `changed().await` is already buffered.
//! - reads `current_block` after each head event via the by-reference clock
//!   handle [`Dispatcher::current_block_handle`] (extracted once before the
//!   loop — the `Arc<Mutex<u64>>`). This avoids acquiring the
//!   outer mutex on every event (matches the Python `current_block_ref[0]`
//!   read-by-reference pattern).
//! - locks the outer `Mutex<Dispatcher>` only for the rare pool `release_tx`
//!   on confirm/expire. No outer mutex guard is held across an `.await` (the
//!   release path is synchronous).
//!
//! # Receipt fetch and canonical inclusion recheck
//!
//! JSON-RPC `eth_getTransactionReceipt` answers `null` for a hash the node has
//! not included yet, and the receipt for one it has: "not yet included" is a
//! state of the chain, not an error. A receipt also names the block it was
//! included in, and after a reorg that block hash can be orphaned even when a
//! receipt still answers. The typed receipt fields (`block_number`,
//! `block_hash`) therefore ride [`ReceiptInclusion`], and the monitor
//! rechecks the receipt's block hash against the node's canonical hash at that
//! height before confirming. The concrete impl (`PyReceiptProbe`) lives in
//! `degenbot-python` (`submission/submit.rs`) and consumes the
//! `AlloyProvider` `get_transaction_receipt` leaf (which reads the node
//! uncached).
//!
//! # Parity gate (`docs/architecture/parity-gate.md`)
//!
//! Property tests pin the lifecycle state machine:
//! - confirm-on-first-receipt (release pools, return `Confirmed`),
//! - expire-after-threshold (release pools, return `Expired(blocks_waited)`),
//! - release-on-both-paths (no leaked pool reservation),
//! - head-event cadence (one receipt probe per head event, plus the initial
//!   probe — no fixed-interval timer).
//!
//! Behavioral parity vs the Python `monitor_pending_transaction` loop
//! shapes (the `while True` / `sleep(1)` / `except TransactionNotFound` /
//! `blocks_waited > BLOCKS_BEFORE_NONCE_EXPIRES` control flow). The numeric
//! policy is IDENTICAL (inclusion = first receipt; expiry =
//! `blocks_waited > blocks_before_nonce_expires` read from the shared clock);
//! only the wait mechanism changed — from a 1s timer to the real head event
//! published by [`Dispatcher::advance_block`].

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use alloy::primitives::B256;

use crate::dispatcher::{CommittedTx, Dispatcher, PoolKey};
use crate::{SubmissionError, SubmissionResult};

/// Network constant: a pending tx is voided after this many blocks without
/// inclusion. Five blocks is the mainnet window — past it the tx is treated as
/// dropped, and its pools and nonce are released to the next candidate.
pub const BLOCKS_BEFORE_NONCE_EXPIRES: u64 = 5;

/// The pending-tx coordination view.
///
/// The submit orchestration constructs this after
/// `eth_sendRawTransaction` returns the hash, then spawns
/// [`monitor_pending_transaction`] over it. `pools` holds the Rust pool keys
/// (V4 `pool_id_hex` / V2–V3 pool address) locked by the tx — typed as
/// [`PoolKey`] (the dispatcher's pool-key newtype) so the
/// [`Dispatcher::release_tx`] path is type-consistent. The Python `set[str]`
/// maps 1:1 to `HashSet<PoolKey>` via [`PoolKey::from`]. `nonce` names the
/// authority slot the tx was signed against; the monitor carries it for
/// tracing and surfaces it to the owning lane, which releases an expired
/// broadcast through the authority.
#[derive(Debug, Clone)]
pub struct SubmittedTx {
    /// The submitted transaction's hash (`tx_hash`)
    pub tx_hash: B256,
    /// The account nonce the tx was submitted with. The dispatcher no longer
    /// holds it — nonce lifecycle is the `NonceAuthority`'s — but the monitor
    /// carries it for tracing and for the owning lane's expiry release.
    pub nonce: u64,
    /// The pool keys locked by the tx (held in `pending_pools` until release).
    pub pools: HashSet<PoolKey>,
    /// The block at which the tx was submitted (the expiry baseline —
    /// `blocks_waited = current_block - submission_block`).
    pub submission_block: u64,
}

impl SubmittedTx {
    /// Construct a pending-tx coordination view.
    #[must_use]
    pub fn new(tx_hash: B256, nonce: u64, pools: HashSet<PoolKey>, submission_block: u64) -> Self {
        Self {
            tx_hash,
            nonce,
            pools,
            submission_block,
        }
    }

    /// Project this pending-tx view onto the dispatcher's pool-release record
    /// (the [`CommittedTx`] consumed by [`Dispatcher::release_tx`]).
    #[must_use]
    pub fn to_committed(&self) -> CommittedTx {
        CommittedTx::new(self.pools.iter().cloned().collect())
    }
}

/// A monitor's expiry verdict for one broadcast. The fields are private so
/// only the monitor's terminal path can mint one; the authority accepts it as
/// the capability that lets a lane free the broadcast's nonce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiredBroadcast {
    nonce: u64,
    blocks_waited: u64,
}

impl ExpiredBroadcast {
    const fn new(nonce: u64, blocks_waited: u64) -> Self {
        Self {
            nonce,
            blocks_waited,
        }
    }

    /// The nonce the monitor observed expire.
    #[must_use]
    pub const fn nonce(&self) -> u64 {
        self.nonce
    }

    /// Blocks elapsed between submission and expiry.
    #[must_use]
    pub const fn blocks_waited(&self) -> u64 {
        self.blocks_waited
    }
}

impl degenbot_substrate::nonce::BroadcastExpiryVerdict for ExpiredBroadcast {
    fn nonce(&self) -> u64 {
        self.nonce
    }
}

/// The outcome of monitoring a pending transaction.
///
/// The monitor's two terminal verdicts: `Confirmed` (receipt found) or
/// `Expired` (threshold exceeded without inclusion).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorOutcome {
    /// The tx was mined — the pools were released and confirmation was
    /// logged.
    Confirmed {
        /// The block at which confirmation was detected (read from the
        /// dispatcher's by-reference clock handle).
        confirmed_at_block: u64,
    },
    /// The tx was not mined within the expiry window — the pools were
    /// released (nonce lifecycle belongs to the `NonceAuthority`).
    Expired {
        /// Blocks elapsed between submission and expiry (matches the Python
        /// `blocks_waited` log value).
        blocks_waited: u64,
        /// The monitor-minted capability that releases the expired nonce.
        verdict: ExpiredBroadcast,
    },
}

impl MonitorOutcome {
    /// Whether the outcome is [`MonitorOutcome::Confirmed`].
    #[must_use]
    pub fn is_confirmed(&self) -> bool {
        matches!(self, Self::Confirmed { .. })
    }

    /// Whether the outcome is [`MonitorOutcome::Expired`].
    #[must_use]
    pub fn is_expired(&self) -> bool {
        matches!(self, Self::Expired { .. })
    }
}

/// The typed block identity a transaction receipt names.
///
/// Both fields are the receipt's own inclusion evidence — the block height and
/// the block hash — so confirmation can recheck canonicality instead of
/// treating mere receipt presence as proof the transaction landed on the
/// canonical chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceiptInclusion {
    /// The height of the block the receipt names.
    pub block_number: u64,
    /// The hash of the block the receipt names.
    pub block_hash: B256,
}

impl ReceiptInclusion {
    /// Construct a receipt inclusion identity from its typed receipt fields.
    #[must_use]
    pub const fn new(block_number: u64, block_hash: B256) -> Self {
        Self {
            block_number,
            block_hash,
        }
    }
}

/// The receipt and canonical-chain probe the monitor depends on.
///
/// A minimal async trait abstracting `get_transaction_receipt` plus the
/// canonical block-hash read so the monitor is:
/// - testable with a mock (the parity-gate property tests inject a controllable
///   probe).
///
/// The concrete impl (`PyReceiptProbe`) lives in `degenbot-python`
/// (`submission/submit.rs`) and consumes `AlloyProvider::get_transaction_receipt`
/// (typed receipt fields extracted into [`ReceiptInclusion`]; `Err(e)`
/// propagates). An absent receipt is a state of the chain, not a failure — only
/// a transport error propagates. An orphaned receipt (its block hash does not
/// match the node's canonical hash at that height) is NOT inclusion: the
/// monitor keeps waiting, so a re-included transaction confirms on a later
/// head.
///
/// Returns a pinned, boxed, `Send` future so the trait is object-safe and
/// the monitor's spawned task future is `Send` (tokio `JoinSet` requires
/// `Send` futures).
pub trait ReceiptProbe: Send + Sync {
    /// The receipt's typed inclusion identity for `tx_hash`, or `None` when
    /// the node holds no receipt (pending or not yet mined).
    fn receipt_inclusion(
        &self,
        tx_hash: B256,
    ) -> Pin<Box<dyn Future<Output = SubmissionResult<Option<ReceiptInclusion>>> + Send + '_>>;

    /// The canonical block hash at `block_number`, or `None` when the node
    /// holds no block at that height.
    fn canonical_block_hash(
        &self,
        block_number: u64,
    ) -> Pin<Box<dyn Future<Output = SubmissionResult<Option<B256>>> + Send + '_>>;

    /// Whether `tx_hash` is included in a canonical block: a receipt exists and
    /// its `block_hash` matches the canonical block at `block_number`.
    ///
    /// A convenience for one-shot liveness gates; the monitor itself performs
    /// the two reads so the recheck is structural rather than delegated.
    fn receipt_found(
        &self,
        tx_hash: B256,
    ) -> Pin<Box<dyn Future<Output = SubmissionResult<bool>> + Send + '_>> {
        Box::pin(async move {
            let Some(inclusion) = self.receipt_inclusion(tx_hash).await? else {
                return Ok(false);
            };
            let canonical = self.canonical_block_hash(inclusion.block_number).await?;
            Ok(canonical == Some(inclusion.block_hash))
        })
    }
}

/// Structural owner of the pending-tx pool release.
///
/// `monitor_pending_transaction` releases the tx's pool reservations on its
/// enumerated terminal paths (confirmed, expired, dispatcher-gone). Every
/// *other* way out of the loop used to strand them: `Dispatcher::abort_all_tasks`
/// (reachable from the pyo3 boundary) drops the monitor future mid-
/// `changed().await`, and a receipt-probe error returns before any release.
/// Carrying the release in a value whose `Drop` runs on every exit makes those
/// paths release too, without enumerating them.
///
/// Single-owner discipline: the guard is the ONLY caller of
/// [`Dispatcher::release_tx`] in this module. The terminal paths call
/// [`ReservationGuard::release`] eagerly (preserving the established
/// release-then-telemetry ordering) and `Drop` calls the same method; `committed`
/// is an `Option` so the second call — `Drop` after an eager release — is a
/// no-op. One owner, exactly one release per tx.
struct ReservationGuard<'a> {
    /// The dispatcher whose pool mutual-exclusion set the tx holds.
    dispatcher: &'a Mutex<Dispatcher>,
    /// The tx to release; `None` once released, so `Drop` cannot release twice.
    committed: Option<CommittedTx>,
}

impl ReservationGuard<'_> {
    /// Release the tx's pools now and disarm (idempotent). Called explicitly on
    /// the terminal paths and again by `Drop`; the take-guarded `Option` makes
    /// the second call a no-op.
    fn release(&mut self) {
        if let Some(committed) = self.committed.take() {
            #[expect(clippy::expect_used)] // poisoned sync-guard = process bug; panic loudly
            {
                self.dispatcher
                    .lock()
                    .expect("dispatcher mutex poisoned")
                    .release_tx(&committed);
            }
        }
    }
}

impl Drop for ReservationGuard<'_> {
    fn drop(&mut self) {
        // The cancellation backstop: a dropped monitor future (task abort) or an
        // early `return Err` reaches here armed, so the reservation is freed even
        // though no terminal path ran. Synchronous — no `.await`, and no lock
        // guard is held across a suspension point.
        self.release();
    }
}

/// Monitor a submitted transaction until it confirms or expires.
///
/// Probes [`ReceiptProbe::receipt_found`] once immediately and
/// then once per real head event — awaited via [`Dispatcher::block_events`]
/// (a `tokio::sync::watch<u64>` fed by [`Dispatcher::advance_block`]) — so the
/// monitor reacts at head granularity, not at a fixed timer interval. On
/// receipt → release pools via [`Dispatcher::release_tx`] + return
/// [`MonitorOutcome::Confirmed`]; on `blocks_waited > blocks_before_nonce_expires`
/// without inclusion → release pools + return
/// [`MonitorOutcome::Expired`]. The numeric policy is unchanged. Nonce release
/// is the authority's: a confirmed broadcast lands at the next head, and the
/// owning lane releases an expired one.
///
/// Reads the current block after each head event via the by-reference clock
/// handle [`Dispatcher::current_block_handle`] (the `Arc<Mutex<u64>>`) —
/// extracted once before the loop — so the per-event clock read
/// does NOT acquire the outer dispatcher mutex (matches the Python
/// `current_block_ref[0]` read-by-reference pattern). The outer
/// `Mutex<Dispatcher>` is locked only for the rare `release_tx` on
/// confirm/expire; no guard is held across an `.await`. The release itself is
/// carried by a [`ReservationGuard`] whose `Drop` runs on every exit, so a task
/// abort ([`Dispatcher::abort_all_tasks`]) or an early `return Err` cannot
/// strand the tx's pool reservations.
///
/// # Cancel safety
///
/// **Cancel-safe**: the reservations this monitor holds are owned by a
/// `ReservationGuard` whose `Drop` releases them on **any** exit from the
/// future — cooperative return, an early `return Err` from the probe, or a
/// task abort that drops the future mid-`.await`. Tokio's cancellation
/// contract runs `Drop` for every local live across the suspension point, and
/// the guard is such a local, so a cancelled monitor cannot leak the tx's
/// pool reservations. This release-exactly-once property is pinned by the
/// module's guard/reservation tests.
///
/// **The fence**: this guard is the fix for the audit's leak — the original
/// port released pools only on its terminal branches, so a task abort
/// (reachable from the `pyo3` boundary via
/// [`Dispatcher::abort_all_tasks`]) stranded them with no terminal path and no
/// observer. The `Drop` backstop is the fence: any future edit that releases
/// reservations OUTSIDE the guard reopens the leak. Do not add an eager
/// release that bypasses the guard, and do not hold an `.await` across the
/// guard's `Drop` (its `release` is deliberately synchronous — no lock guard
/// held across a suspension point).
///
/// # Errors
/// Propagates [`crate::SubmissionError`] if the receipt probe itself fails
/// with anything other than "not found" (an unlanded tx is a state; a transport
/// or node error propagates as the submission error), or if the dispatcher
/// head-event source is dropped while the tx is pending (no further head can
/// arrive, so the tx can never confirm or expire).
///
/// # Panics
/// Panics if either the dispatcher or the by-reference block-clock mutex
/// is poisoned (a coordinated task panicked while holding it —
/// unrecoverable; matches the Python assumption that the
/// `current_block_ref` list is always readable). The panic surfaces in the
/// spawned monitor task, which `JoinSet` reaps as a failed join.
///
/// # Spawning
/// The submit orchestration spawns this as a tokio task tracked by
/// [`Dispatcher::track_task`] — the returned future is `Send` (the
/// `ReceiptProbe` future is `Send`).
pub async fn monitor_pending_transaction(
    tx: SubmittedTx,
    probe: &(impl ReceiptProbe + ?Sized),
    dispatcher: &Mutex<Dispatcher>,
    blocks_before_nonce_expires: u64,
) -> SubmissionResult<MonitorOutcome> {
    // Extract the by-reference block clock handle + the head-event receiver
    // ONCE (before the loop) so the per-event `current_block` read avoids
    // acquiring the outer dispatcher mutex (the handle is the inner
    // `Arc<Mutex<u64>>`) and the receiver is registered before the
    // first probe (no head event can slip between subscription and the loop).
    // OTel tier-1 - one Jaeger node per awaited receipt
    // (degenbot.bundle.monitor); parents under the block/solve spans when
    // pump-driven. Inert without a subscriber.
    let span = tracing::info_span!(
        "degenbot.bundle.monitor",
        nonce = tx.nonce,
        submission_block = tx.submission_block,
        monitor.result = tracing::field::Empty,
        monitor.confirmed_at_block = tracing::field::Empty,
        monitor.blocks_waited = tracing::field::Empty,
    );
    let _guard = span.enter();
    #[expect(clippy::expect_used)] // poisoned sync-guard = process bug; panic loudly
    let (block_ref, mut block_events) = {
        let dispatcher = dispatcher.lock().expect("dispatcher mutex poisoned");
        (dispatcher.current_block_handle(), dispatcher.block_events())
    };
    // Structural release owner: the guard carries the tx's pool reservations
    // and releases them on Drop, so a task abort (`Dispatcher::abort_all_tasks`,
    // reachable from the pyo3 boundary) or a probe error cannot strand them. The
    // terminal paths below still release eagerly — through the guard — to keep
    // the established release-then-telemetry ordering; their `Drop` is then a
    // no-op.
    let mut reservation = ReservationGuard {
        dispatcher,
        committed: Some(tx.to_committed()),
    };

    loop {
        // Receipt check: once immediately, then once per head event. The
        // monitor is woken by `advance_block`, never by a fixed-interval
        // timer.
        let inclusion = match probe.receipt_inclusion(tx.tx_hash).await {
            Ok(inclusion) => inclusion,
            Err(e) => {
                span.record("monitor.result", "error");
                // No eager release: the guard's Drop frees the pools on this
                // early return (the structural-release policy).
                return Err(e);
            }
        };
        if let Some(inclusion) = inclusion {
            // A receipt alone is not confirmation: recheck the typed receipt
            // block hash against the node's canonical hash at that height, so
            // an orphaned receipt (including one cached before a reorg) cannot
            // confirm a transaction that did not land on the canonical chain.
            let canonical = match probe.canonical_block_hash(inclusion.block_number).await {
                Ok(canonical) => canonical,
                Err(e) => {
                    span.record("monitor.result", "error");
                    return Err(e);
                }
            };
            if canonical == Some(inclusion.block_hash) {
                // receipt found in a canonical block → confirmed: release the
                // pools, return.
                #[expect(clippy::expect_used)] // poisoned sync-guard = process bug; panic loudly
                let confirmed_at = *block_ref.lock().expect("current_block mutex poisoned");
                reservation.release();
                span.record("monitor.result", "confirmed");
                span.record("monitor.confirmed_at_block", confirmed_at);
                return Ok(MonitorOutcome::Confirmed {
                    confirmed_at_block: confirmed_at,
                });
            }
            tracing::debug!(
                tx = %tx.tx_hash,
                block = inclusion.block_number,
                receipt_hash = %inclusion.block_hash,
                canonical_hash = ?canonical,
                "receipt block is not canonical; continuing to monitor"
            );
        }
        // not yet included → check the expiry window against the shared clock.
        #[expect(clippy::expect_used)] // poisoned sync-guard = process bug; panic loudly
        let current_block = *block_ref.lock().expect("current_block mutex poisoned");
        let blocks_waited = current_block.saturating_sub(tx.submission_block);
        if blocks_waited > blocks_before_nonce_expires {
            span.record("monitor.result", "expired");
            span.record("monitor.blocks_waited", blocks_waited);
            reservation.release();
            return Ok(MonitorOutcome::Expired {
                blocks_waited,
                verdict: ExpiredBroadcast::new(tx.nonce, blocks_waited),
            });
        }
        // Neither included nor expired → park until the next head event. The
        // `watch` receiver buffers the latest height, so a head that advanced
        // while the checks above ran already resolves `changed()`.
        if block_events.changed().await.is_err() {
            // The head source is gone: no further event can arrive, so the tx
            // can never confirm or expire. Release the pools and surface the
            // broken coordination state rather than park forever.
            reservation.release();
            span.record("monitor.result", "dispatcher_gone");
            return Err(SubmissionError::MonitorProbe(
                "dispatcher dropped while monitoring pending tx".to_string(),
            ));
        }
    }
}

/// Convenience: monitor using [`BLOCKS_BEFORE_NONCE_EXPIRES`] as the
/// threshold (the mainnet default). Matches the Python
/// `monitor_pending_transaction` call shape that reads the module-level
/// `BLOCKS_BEFORE_NONCE_EXPIRES` constant.
///
/// # Errors
/// See [`monitor_pending_transaction`].
///
/// # Panics
/// See [`monitor_pending_transaction`].
pub async fn monitor_pending_transaction_default(
    tx: SubmittedTx,
    probe: &(impl ReceiptProbe + ?Sized),
    dispatcher: &Mutex<Dispatcher>,
) -> SubmissionResult<MonitorOutcome> {
    monitor_pending_transaction(tx, probe, dispatcher, BLOCKS_BEFORE_NONCE_EXPIRES).await
}

#[expect(clippy::unwrap_used, clippy::panic)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatcher::Dispatcher;
    use crate::submission_ledger::SubmissionLedger;
    use degenbot_substrate::nonce::{LanePolicy, NonceAuthority};
    use proptest::prelude::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    /// A deterministic head-event-driven mock probe.
    ///
    /// Each call is one monitor receipt probe. While the tx is pending
    /// (call # < `confirm_at`) the probe advances the shared block clock by
    /// one block via [`Dispatcher::advance_block`] — which publishes the head
    /// event that wakes the monitor — and returns `false`. On the confirming
    /// call it returns `true` without advancing. `confirm_at == u64::MAX`
    /// never confirms (and advances on every call).
    struct StepProbe {
        dispatcher: Arc<Mutex<Dispatcher>>,
        confirm_at: u64,
        calls: AtomicU64,
    }

    impl StepProbe {
        fn new(dispatcher: Arc<Mutex<Dispatcher>>, confirm_at: u64) -> Self {
            Self {
                dispatcher,
                confirm_at,
                calls: AtomicU64::new(0),
            }
        }

        fn calls(&self) -> u64 {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl ReceiptProbe for StepProbe {
        fn receipt_inclusion(
            &self,
            _tx_hash: B256,
        ) -> Pin<Box<dyn Future<Output = SubmissionResult<Option<ReceiptInclusion>>> + Send + '_>>
        {
            Box::pin(async move {
                let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                let dispatcher = self.dispatcher.lock().unwrap();
                let current = dispatcher.current_block();
                if self.confirm_at != u64::MAX && n >= self.confirm_at {
                    return Ok(Some(ReceiptInclusion::new(current, block_hash(current))));
                }
                // Still pending: emulate the chain reaching the next head.
                // `advance_block` publishes the event that wakes the monitor.
                let next = current + 1;
                dispatcher.advance_block(next);
                Ok(None)
            })
        }

        fn canonical_block_hash(
            &self,
            block_number: u64,
        ) -> Pin<Box<dyn Future<Output = SubmissionResult<Option<B256>>> + Send + '_>> {
            Box::pin(async move { Ok(Some(block_hash(block_number))) })
        }
    }

    /// A probe that confirms once the shared clock reaches `confirm_at_block`
    /// (i.e. after a real head event), with no timer involvement.
    struct ClockProbe {
        dispatcher: Arc<Mutex<Dispatcher>>,
        confirm_at_block: u64,
        calls: AtomicU64,
        entered: Arc<tokio::sync::Notify>,
    }

    impl ClockProbe {
        fn new(dispatcher: Arc<Mutex<Dispatcher>>, confirm_at_block: u64) -> Self {
            Self {
                dispatcher,
                confirm_at_block,
                calls: AtomicU64::new(0),
                entered: Arc::new(tokio::sync::Notify::new()),
            }
        }

        fn calls(&self) -> u64 {
            self.calls.load(Ordering::SeqCst)
        }

        fn entered(&self) -> Arc<tokio::sync::Notify> {
            Arc::clone(&self.entered)
        }
    }

    impl ReceiptProbe for ClockProbe {
        fn receipt_inclusion(
            &self,
            _tx_hash: B256,
        ) -> Pin<Box<dyn Future<Output = SubmissionResult<Option<ReceiptInclusion>>> + Send + '_>>
        {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.entered.notify_one();
                let block = self.dispatcher.lock().unwrap().current_block();
                if block >= self.confirm_at_block {
                    Ok(Some(ReceiptInclusion::new(block, block_hash(block))))
                } else {
                    Ok(None)
                }
            })
        }

        fn canonical_block_hash(
            &self,
            block_number: u64,
        ) -> Pin<Box<dyn Future<Output = SubmissionResult<Option<B256>>> + Send + '_>> {
            Box::pin(async move { Ok(Some(block_hash(block_number))) })
        }
    }

    /// Deterministic canonical block hash for a height in the synthetic chain.
    fn block_hash(block: u64) -> B256 {
        let mut bytes = [0u8; 32];
        bytes[24..].copy_from_slice(&block.to_be_bytes());
        B256::from(bytes)
    }

    /// A probe whose first receipt names an orphaned block hash while the node
    /// reports a different canonical hash at that height, then re-includes the
    /// tx in the canonical block on the next probe.
    struct ReorgedReceiptProbe {
        dispatcher: Arc<Mutex<Dispatcher>>,
        calls: AtomicU64,
        canonical_checks: AtomicU64,
    }

    impl ReorgedReceiptProbe {
        fn new(dispatcher: Arc<Mutex<Dispatcher>>) -> Self {
            Self {
                dispatcher,
                calls: AtomicU64::new(0),
                canonical_checks: AtomicU64::new(0),
            }
        }
    }

    impl ReceiptProbe for ReorgedReceiptProbe {
        fn receipt_inclusion(
            &self,
            _tx_hash: B256,
        ) -> Pin<Box<dyn Future<Output = SubmissionResult<Option<ReceiptInclusion>>> + Send + '_>>
        {
            Box::pin(async move {
                let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    // Emulate the next head arriving with the old receipt still
                    // pointing at a pre-reorg block hash.
                    let dispatcher = self.dispatcher.lock().unwrap();
                    let next = dispatcher.current_block() + 1;
                    dispatcher.advance_block(next);
                    return Ok(Some(ReceiptInclusion::new(next, B256::repeat_byte(0xaa))));
                }
                let block = self.dispatcher.lock().unwrap().current_block();
                Ok(Some(ReceiptInclusion::new(block, block_hash(block))))
            })
        }

        fn canonical_block_hash(
            &self,
            block_number: u64,
        ) -> Pin<Box<dyn Future<Output = SubmissionResult<Option<B256>>> + Send + '_>> {
            Box::pin(async move {
                self.canonical_checks.fetch_add(1, Ordering::SeqCst);
                Ok(Some(block_hash(block_number)))
            })
        }
    }

    fn sample_tx(submission_block: u64) -> SubmittedTx {
        SubmittedTx::new(
            B256::ZERO,
            42,
            [PoolKey::new("poolA"), PoolKey::new("poolB")]
                .into_iter()
                .collect(),
            submission_block,
        )
    }

    fn sample_tx_variant(nonce: u64, pool: &str, submission_block: u64) -> SubmittedTx {
        SubmittedTx::new(
            B256::ZERO,
            nonce,
            [PoolKey::new(pool)].into_iter().collect(),
            submission_block,
        )
    }

    /// Pre-reserve the tx's pools (mirrors what the submit orchestration
    /// does before spawning the monitor).
    fn reserve_tx_state(dispatcher: &mut Dispatcher, tx: &SubmittedTx) {
        dispatcher.reserve_pools(tx.pools.iter().cloned());
    }

    #[tokio::test]
    async fn confirm_on_first_probe_releases_pools() {
        let mut dispatcher = Dispatcher::for_block(100);
        let tx = sample_tx(100);
        reserve_tx_state(&mut dispatcher, &tx);
        assert!(dispatcher.is_pool_pending(&PoolKey::new("poolA")));
        let dispatcher = Arc::new(Mutex::new(dispatcher));

        let probe = StepProbe::new(Arc::clone(&dispatcher), 1); // confirms on probe #1
        let outcome = monitor(tx, &probe, &dispatcher, BLOCKS_BEFORE_NONCE_EXPIRES)
            .await
            .unwrap();

        assert_eq!(
            outcome,
            MonitorOutcome::Confirmed {
                confirmed_at_block: 100
            }
        );
        assert_eq!(probe.calls(), 1);
        assert!(!dispatcher
            .lock()
            .unwrap()
            .is_pool_pending(&PoolKey::new("poolA")));
        assert!(!dispatcher
            .lock()
            .unwrap()
            .is_pool_pending(&PoolKey::new("poolB")));
    }

    #[tokio::test]
    async fn confirm_on_later_head_event_releases() {
        let mut dispatcher = Dispatcher::for_block(100);
        let tx = sample_tx(100);
        reserve_tx_state(&mut dispatcher, &tx);
        let dispatcher = Arc::new(Mutex::new(dispatcher));

        let probe = StepProbe::new(Arc::clone(&dispatcher), 3); // confirms on probe #3
        let outcome = monitor(tx, &probe, &dispatcher, BLOCKS_BEFORE_NONCE_EXPIRES)
            .await
            .unwrap();
        assert!(matches!(outcome, MonitorOutcome::Confirmed { .. }));
        assert_eq!(probe.calls(), 3);
        assert!(!dispatcher
            .lock()
            .unwrap()
            .is_pool_pending(&PoolKey::new("poolA")));
    }

    #[tokio::test]
    async fn expire_after_threshold_releases_pools() {
        // The chain advances one block per head event; the tx never confirms.
        let mut dispatcher = Dispatcher::for_block(100);
        let tx = sample_tx(100);
        reserve_tx_state(&mut dispatcher, &tx);
        let dispatcher = Arc::new(Mutex::new(dispatcher));
        let probe = StepProbe::new(Arc::clone(&dispatcher), u64::MAX);

        let outcome = monitor(tx, &probe, &dispatcher, BLOCKS_BEFORE_NONCE_EXPIRES)
            .await
            .unwrap();

        // expiry: blocks_waited > 5. Clock starts at 100; submission_block 100;
        // one +1 advance per probe → blocks_waited=1..6>5 on probe #6.
        match outcome {
            MonitorOutcome::Expired { blocks_waited, .. } => {
                assert_eq!(
                    blocks_waited,
                    BLOCKS_BEFORE_NONCE_EXPIRES + 1,
                    "expiry fires on the first block past the threshold"
                );
            }
            other @ MonitorOutcome::Confirmed { .. } => panic!("expected Expired, got {other:?}"),
        }
        assert!(!dispatcher
            .lock()
            .unwrap()
            .is_pool_pending(&PoolKey::new("poolA")));
        assert!(!dispatcher
            .lock()
            .unwrap()
            .is_pool_pending(&PoolKey::new("poolB")));
    }

    #[tokio::test]
    async fn release_on_both_paths_no_leak() {
        // Regression: neither path may leak a pool. Both Confirmed and
        // Expired must call release_tx exactly once.
        // (confirm_at, expect_confirm)
        let cases = [(1u64, true), (u64::MAX, false)];
        for (confirm_at, expect_confirm) in cases {
            let mut dispatcher = Dispatcher::for_block(100);
            let tx = sample_tx_variant(7, "pX", 100);
            reserve_tx_state(&mut dispatcher, &tx);
            let dispatcher = Arc::new(Mutex::new(dispatcher));
            let probe = StepProbe::new(Arc::clone(&dispatcher), confirm_at);
            let outcome = monitor(tx, &probe, &dispatcher, BLOCKS_BEFORE_NONCE_EXPIRES)
                .await
                .unwrap();
            assert_eq!(outcome.is_confirmed(), expect_confirm);
            assert!(
                !dispatcher
                    .lock()
                    .unwrap()
                    .is_pool_pending(&PoolKey::new("pX")),
                "pool leaked"
            );
        }
    }

    /// A receipt whose block hash is orphaned is NOT confirmation: the monitor
    /// rechecks canonical inclusion, keeps waiting, and confirms only once the
    /// transaction is re-included in the canonical block.
    #[tokio::test]
    async fn orphaned_receipt_does_not_confirm_until_canonical_reinclusion() {
        let mut dispatcher = Dispatcher::for_block(100);
        let tx = sample_tx(100);
        reserve_tx_state(&mut dispatcher, &tx);
        let dispatcher = Arc::new(Mutex::new(dispatcher));
        let probe = ReorgedReceiptProbe::new(Arc::clone(&dispatcher));

        let outcome = monitor(tx, &probe, &dispatcher, BLOCKS_BEFORE_NONCE_EXPIRES)
            .await
            .unwrap();

        assert_eq!(
            outcome,
            MonitorOutcome::Confirmed {
                confirmed_at_block: 101
            },
            "the orphaned receipt must not confirm; the re-included receipt does"
        );
        assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            probe.canonical_checks.load(Ordering::SeqCst),
            2,
            "every receipt candidate is checked against the canonical chain"
        );
    }

    /// Cancellation safety: a monitor task aborted mid-await (the
    /// `Dispatcher::abort_all_tasks` shape, reachable from the pyo3 boundary)
    /// must not strand the tx's pool reservations.
    ///
    /// On cancellation NO terminal path runs — the future is simply dropped —
    /// so a path-enumerated release would leak here. The [`ReservationGuard`]'s
    /// `Drop` frees the reservation instead, which is the whole point of making
    /// the release structural rather than enumerated.
    ///
    /// The monitor owns the dispatcher's pool reservation (`Drop` calls
    /// [`Dispatcher::release_tx`]); the account nonce lane's release stays the
    /// owning strategy lane's per this module's docs, so the assertion here is
    /// on the reservation set the monitor is responsible for, plus a stamp on
    /// the tx's nonce lane to show the abort wedges nothing the monitor held.
    #[tokio::test]
    async fn abort_releases_reservations() {
        let mut dispatcher = Dispatcher::for_block(100);
        let tx = sample_tx_variant(0xAB, "abortPool", 100);
        let tx_nonce = tx.nonce;
        reserve_tx_state(&mut dispatcher, &tx);
        let dispatcher = Arc::new(Mutex::new(dispatcher));
        assert!(dispatcher
            .lock()
            .unwrap()
            .is_pool_pending(&PoolKey::new("abortPool")));

        // The nonce lane the tx was signed against (the reservation the monitor
        // does NOT own — asserted only to show the abort leaves it stampable).
        let authority = Arc::new(NonceAuthority::new(tx_nonce));
        let lane = authority.mint_lane(
            "abort-probe",
            Arc::new(SubmissionLedger::new()),
            LanePolicy::default(),
        );

        // A never-confirming, never-advancing probe: with the clock parked at
        // the submission block, `blocks_waited` stays 0 and no receipt is ever
        // found, so the monitor parks on `block_events.changed()` and only the
        // abort ends it.
        let probe = Arc::new(ClockProbe::new(Arc::clone(&dispatcher), u64::MAX));
        let entered = probe.entered();
        let task_probe = Arc::clone(&probe);
        let task_dispatcher = Arc::clone(&dispatcher);
        let handle = tokio::spawn(async move {
            monitor_pending_transaction(
                tx,
                task_probe.as_ref(),
                task_dispatcher.as_ref(),
                BLOCKS_BEFORE_NONCE_EXPIRES,
            )
            .await
        });

        // Wait until the monitor has taken its first probe — by then the guard
        // is constructed and the task is parked. Aborting before the first poll
        // would drop the future before the guard exists, which is not the
        // cancellation window this test pins.
        entered.notified().await;

        handle.abort();
        assert!(
            handle.await.unwrap_err().is_cancelled(),
            "the monitor must end by cancellation, not completion"
        );

        // The Drop guard released the reservation on cancellation.
        assert!(
            !dispatcher
                .lock()
                .unwrap()
                .is_pool_pending(&PoolKey::new("abortPool")),
            "an aborted monitor stranded its pool reservation"
        );
        assert_eq!(
            dispatcher.lock().unwrap().pending_pool_count(),
            0,
            "no reservation may survive the abort"
        );

        // The nonce lane is free: nothing the aborted monitor held wedges it.
        assert_eq!(lane.stamp().unwrap().nonce(), tx_nonce);
    }

    // ── head-event behaviour (replaces the old poll-sleep cadence test) ──

    /// Inclusion is gated on a real head event, not a timer: with the tx
    /// pending and no head event emitted, the monitor stays parked no matter
    /// how much wall-clock time elapses; a single `advance_block` (the head
    /// event) wakes it and resolves `Confirmed`.
    #[tokio::test]
    async fn inclusion_resolves_on_head_event_not_timer() {
        let mut dispatcher = Dispatcher::for_block(100);
        let tx = sample_tx_variant(0xEE, "eventPool", 100);
        reserve_tx_state(&mut dispatcher, &tx);
        let dispatcher = Arc::new(Mutex::new(dispatcher));

        // Confirms only once the shared clock reaches 101 (i.e. after a head
        // event). The initial probe sees 100 → false, so it parks.
        let probe = ClockProbe::new(Arc::clone(&dispatcher), 101);
        let mut fut = Box::pin(monitor_pending_transaction(
            tx,
            &probe,
            &dispatcher,
            BLOCKS_BEFORE_NONCE_EXPIRES,
        ));

        // No head event yet: poll the monitor ONCE and prove it is pending —
        // a head-event gate, not a timer that could resolve after a delay.
        assert!(
            futures_util::FutureExt::now_or_never(fut.as_mut()).is_none(),
            "monitor resolved without a head event"
        );
        assert_eq!(probe.calls(), 1, "only the initial probe ran");

        // Emit exactly one head event.
        dispatcher.lock().unwrap().advance_block(101);

        let outcome = fut.await.unwrap();
        assert_eq!(
            outcome,
            MonitorOutcome::Confirmed {
                confirmed_at_block: 101
            }
        );
        assert_eq!(probe.calls(), 2, "one receipt probe per head event");
        assert!(!dispatcher
            .lock()
            .unwrap()
            .is_pool_pending(&PoolKey::new("eventPool")));
    }

    // ── proptest: lifecycle state machine ────────────────────────────────

    proptest! {
        /// For any threshold T in 1..30 and a probe that confirms on call
        /// `confirm_at` (1..40), the outcome is Confirmed iff the confirm call
        /// wins the race against the expiry call; either way the pools are
        /// released exactly once (no leak).
        #[test]
        fn prop_lifecycle_state_machine(
            threshold in 1u64..30,
            confirm_at in 1u64..40,
        ) {
            let rt = tokio::runtime::Runtime::new().unwrap();
            let outcome = rt.block_on(async move {
                let mut dispatcher = Dispatcher::for_block(1000);
                let tx = sample_tx_variant(5, "pP", 1000);
                reserve_tx_state(&mut dispatcher, &tx);
                let dispatcher = Arc::new(Mutex::new(dispatcher));
                let probe = StepProbe::new(Arc::clone(&dispatcher), confirm_at);
                monitor(tx, &probe, &dispatcher, threshold).await.unwrap()
            });

            // StepProbe advances +1/block per pending probe, so on probe #k
            // either the confirm returns true (before any advance) or the
            // monitor reads blocks_waited = k. Expiry first happens on probe
            // #(threshold+1); the receipt gate is evaluated before the expiry
            // gate, so a tie on that probe goes to confirm.
            let expiry_call = threshold + 1;
            let expected_confirm = confirm_at <= expiry_call;
            prop_assert_eq!(
                outcome.is_confirmed(),
                expected_confirm,
                "confirm_at={} threshold={} expiry_call={} outcome={:?}",
                confirm_at, threshold, expiry_call, outcome,
            );
        }

        /// A never-confirm probe always expires; `blocks_waited` strictly
        /// exceeds the threshold and equals `threshold + 1`.
        #[test]
        fn prop_outcome_expired_never_confirm(
            threshold in 1u64..30,
        ) {
            let rt = tokio::runtime::Runtime::new().unwrap();
            let outcome = rt.block_on(async move {
                let mut dispatcher = Dispatcher::for_block(0);
                let tx = sample_tx_variant(9, "pY", 0);
                reserve_tx_state(&mut dispatcher, &tx);
                let dispatcher = Arc::new(Mutex::new(dispatcher));
                let probe = StepProbe::new(Arc::clone(&dispatcher), u64::MAX);
                monitor(tx, &probe, &dispatcher, threshold).await.unwrap()
            });
            match outcome {
                MonitorOutcome::Expired { blocks_waited, .. } => {
                    prop_assert_eq!(blocks_waited, threshold + 1);
                }
                MonitorOutcome::Confirmed { .. } => {
                    panic!("should have expired (never-confirm probe)");
                }
            }
        }

        /// `to_committed` round-trips the pool set.
        #[test]
        fn prop_to_committed_roundtrip(
            nonce in 0u64..1_000_000,
            pool_tags in proptest::collection::hash_set(0u64..1_000, 0..10),
        ) {
            let pools: HashSet<PoolKey> = pool_tags
                .iter()
                .map(|t| PoolKey::new(t.to_string()))
                .collect();
            let tx = SubmittedTx::new(B256::ZERO, nonce, pools.clone(), 100);
            let committed = tx.to_committed();
            let committed_set: HashSet<&PoolKey> = committed.pools.iter().collect();
            let expected: HashSet<&PoolKey> = pools.iter().collect();
            prop_assert_eq!(committed_set, expected);
        }
    }

    // ── helpers ───────────────────────────────────────────────────────────

    /// Test alias for the production monitor (no timer): the loop is driven
    /// by the head events the probes publish via `Dispatcher::advance_block`.
    fn monitor<'a>(
        tx: SubmittedTx,
        probe: &'a impl ReceiptProbe,
        dispatcher: &'a Mutex<Dispatcher>,
        blocks_before_nonce_expires: u64,
    ) -> Pin<Box<dyn Future<Output = SubmissionResult<MonitorOutcome>> + Send + 'a>> {
        Box::pin(monitor_pending_transaction(
            tx,
            probe,
            dispatcher,
            blocks_before_nonce_expires,
        ))
    }

    /// A test-local span capture installed as this thread's subscriber, so
    /// this async test never shares the process-global capture with siblings.
    fn local_span_capture() -> (
        Arc<crate::span_capture::SpanCapture>,
        tracing::subscriber::DefaultGuard,
    ) {
        use tracing_subscriber::layer::SubscriberExt;
        let cap = Arc::new(crate::span_capture::SpanCapture::default());
        let subscriber = tracing_subscriber::registry()
            .with(crate::span_capture::CaptureLayer(Arc::clone(&cap)));
        let guard = tracing::subscriber::set_default(subscriber);
        (cap, guard)
    }

    /// The monitor span records "monitor.result" on every terminal path.
    #[tokio::test]
    async fn monitor_span_records_terminal_outcomes() {
        const CONFIRM_NONCE: u64 = 0xC0FF_EE01;
        const EXPIRE_NONCE: u64 = 0xC0FF_EE02;
        let (cap, _guard) = local_span_capture();

        // Confirmed path: StepProbe confirms on probe #1 (no head event
        // needed — inclusion is observed by the initial probe).
        let mut dispatcher = Dispatcher::for_block(100);
        let tx = sample_tx_variant(CONFIRM_NONCE, "capPoolA", 100);
        reserve_tx_state(&mut dispatcher, &tx);
        let dispatcher = Arc::new(Mutex::new(dispatcher));
        let probe = StepProbe::new(Arc::clone(&dispatcher), 1);
        let outcome =
            monitor_pending_transaction(tx, &probe, &dispatcher, BLOCKS_BEFORE_NONCE_EXPIRES)
                .await
                .unwrap();
        assert!(outcome.is_confirmed());

        // Expired path: never-confirm; each pending probe publishes a head
        // event and advances the clock. Threshold 1 → expiry on probe #2.
        let mut dispatcher = Dispatcher::for_block(100);
        let tx = sample_tx_variant(EXPIRE_NONCE, "capPoolB", 100);
        reserve_tx_state(&mut dispatcher, &tx);
        let dispatcher = Arc::new(Mutex::new(dispatcher));
        let probe = StepProbe::new(Arc::clone(&dispatcher), u64::MAX);
        let outcome = monitor_pending_transaction(tx, &probe, &dispatcher, 1)
            .await
            .unwrap();
        assert!(!outcome.is_confirmed());

        let mut confirmed = 0;
        let mut expired = 0;
        for (name, fields) in cap.snapshot() {
            if name != "degenbot.bundle.monitor" {
                continue;
            }
            match fields.get("nonce").map(String::as_str) {
                Some(v) if v == CONFIRM_NONCE.to_string().as_str() => {
                    assert_eq!(
                        fields.get("monitor.result").map(String::as_str),
                        Some("confirmed")
                    );
                    confirmed += 1;
                }
                Some(v) if v == EXPIRE_NONCE.to_string().as_str() => {
                    assert_eq!(
                        fields.get("monitor.result").map(String::as_str),
                        Some("expired")
                    );
                    expired += 1;
                }
                _ => {}
            }
        }
        assert_eq!(
            confirmed, 1,
            "exactly one confirmed monitor span for {CONFIRM_NONCE}"
        );
        assert_eq!(
            expired, 1,
            "exactly one expired monitor span for {EXPIRE_NONCE}"
        );
    }
}
