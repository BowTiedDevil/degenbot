//! The canonical-head pool sync coordinator (ADR-119, epic `ITMPEG`): the
//! only owner of pool sync-state transitions for one exchange.
//!
//! The coordinator runs the serialized loop of ADR-119 D5 — catch every
//! snapshotted pool up to a fresh canonical head through one shared event
//! scan, then snapshot the next bounded batch of pending pools at a fresh
//! explicit pin — and repeats. Serialization is the correctness mechanism:
//! a pin is selected only after the preceding catch-up completed, so an
//! event discarded for a pending pool (D6) always predates that pool's
//! snapshot pin and is already included in the snapshot state (D5/D6).
//!
//! Family adapters supply chain reads and event applies
//! ([`PoolSyncAdapter`]); the durable cursor store supplies transitions
//! ([`PoolSyncStore`], over the db lane's `pool_sync_cursors` doors in
//! [`DbPoolSyncStore`]). Neither may move a pool between states on its own
//! authority (D1). There is deliberately no block-tag parameter anywhere
//! in this interface: every snapshot read is handed one explicit
//! [`BlockCoordinate`] pin, so an adapter cannot independently read
//! `latest` (D2/D10) — the pin type is the enforcement.
//!
//! Pruning and reorg failures are scoped to the in-flight batch or the
//! affected pool (D7/D9): an aborted snapshot batch returns to pending
//! with nothing committed and retries at a fresh head; a pool whose
//! stored hashes are no longer canonical goes to `ResnapshotRequired`
//! while canonical siblings are untouched. The store has no
//! `Snapshotting -> Pending` edge, so an aborted or crash-stale
//! snapshotting batch returns to pending through `ResnapshotRequired`
//! (its coordinates stay unset or stale-as-evidence, never invented);
//! [`PoolSyncCoordinator::recover_stale_snapshotting`] performs that
//! recovery for a crashed predecessor's in-flight batch.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::Instant;

use alloy::primitives::B256;
use degenbot_db::sync::pool_sync::{ScanFrontier, ScanFrontierAdvance, ScanFrontierOrigin};
use degenbot_db::sync::{
    receipt_retention_floor, BlockCoordinate, EventPosition, PoolCoordinatorRun, PoolSubject,
    PoolSyncError, PoolSyncReport, PoolSyncState, PoolSyncTransaction, ReceiptVerdict, SyncError,
    RECEIPT_RETENTION_BLOCKS,
};
use degenbot_db::{DbError, PoolUpdaterDb};
use rusqlite::Connection;
use thiserror::Error;

use crate::progress::Identity as ProgressIdentity;
use crate::scan_spool::{ScanSpool, ScanSpoolCodec, SpoolSubjectKey, DEFAULT_SPOOL_MEMORY_BUDGET};

/// A family's write surface inside the coordinator's transaction: an
/// adapter issues its family SQL through the connection the store hands
/// it, so family rows and the cursor rows that certify them are one
/// commit (ADR-119 D2). A store with no `SQLite` connection (an in-memory
/// fake) passes `None`, and only real family adapters refuse that.
pub type FamilyWrite<'a> = dyn FnMut(Option<&Connection>) -> Result<(), AdapterError> + 'a;

/// The receipt retention horizon duplicate evidence is bounded by, in
/// blocks behind a pool's synced-through coordinate.
///
/// ADR-119 D4's late-arrival signal is deliberately NARROWED here: an
/// event at or before coverage inside this window with no receipt is a
/// late arrival (`ResnapshotRequired`), while one older than the window is
/// unverifiable and is skipped as a duplicate with its own trace entry.
/// The window exists so receipts stay bounded evidence rather than a
/// second event journal.
pub const RECEIPT_RETENTION_WINDOW_BLOCKS: u64 = RECEIPT_RETENTION_BLOCKS;

/// How far below a live coverage floor an adapter whose discovery is not
/// backed by factory enumeration rescans for creation events.
///
/// A pool's creation log can arrive in a later pass than the one that advanced
/// coverage past its creation block, so a discovery scan bounded only by
/// coverage would never name it. An adapter opts into this explicit lookback
/// through [`PoolSyncAdapter::discovery_lookback_blocks`]; a fresh exchange
/// (no live cursor) still scans from genesis.
pub const DISCOVERY_LOOKBACK_BLOCKS: u64 =
    degenbot_db::discovery_coverage::V4_DISCOVERY_LOOKBACK_BLOCKS;

/// How many blocks one live catch-up scan/commit chunk spans. A ~6.4M-block
/// live range commits in ~65 bounded chunks (plus snapshot batches, still well
/// under the run's 256-step budget), so progress and receipts become durable
/// within a bounded chunk instead of after the whole range scans.
pub const CATCH_UP_SCAN_CHUNK_BLOCKS: u64 = 100_000;

/// One production scan window: the spooled compact events/discoveries plus the
/// continuity evidence the adapter validated while streaming bounded RPC
/// chunks into it.
pub struct WindowScan<E> {
    /// The per-scan ephemeral spool.
    pub spool: ScanSpool<E>,
    /// The actual lower bound of the scan that filled the spool.
    pub scanned_from: Option<u64>,
}

/// The result of one writer-fence fold transaction.
pub struct FoldOutcome {
    /// Sequencing traces produced by the fold, committed only with the
    /// transaction.
    pub traces: Vec<CoordinatorTrace>,
    /// Newly registered subjects.
    pub discoveries: Vec<PoolSubject>,
    /// Live subjects whose coverage advanced to the window through.
    pub advancing: Vec<PoolSubject>,
    /// Subjects marked `ResnapshotRequired` for a late arrival.
    pub late: Vec<PoolSubject>,
    /// Number of applied events.
    pub applied: usize,
}

/// The coverage a catch-up chunk commits beside its family effects and
/// receipts (B2-S1): every listed subject's synced-through coordinate
/// becomes `through`, and subjects that reach `target` become `Ready`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageAdvance {
    subjects: Vec<PoolSubject>,
    through: BlockCoordinate,
    target: BlockCoordinate,
}

impl CoverageAdvance {
    /// Advance `subjects` to `through`, judging readiness against
    /// `target`.
    #[must_use]
    pub const fn new(
        subjects: Vec<PoolSubject>,
        through: BlockCoordinate,
        target: BlockCoordinate,
    ) -> Self {
        Self {
            subjects,
            through,
            target,
        }
    }

    /// An advance that moves nothing.
    #[must_use]
    pub const fn none(through: BlockCoordinate) -> Self {
        Self {
            subjects: Vec::new(),
            through,
            target: through,
        }
    }

    /// The subjects whose coverage this chunk advances.
    #[must_use]
    pub fn subjects(&self) -> &[PoolSubject] {
        &self.subjects
    }

    /// The coordinate coverage reaches.
    #[must_use]
    pub const fn through(&self) -> BlockCoordinate {
        self.through
    }

    /// The coordinate readiness is judged against.
    #[must_use]
    pub const fn target(&self) -> BlockCoordinate {
        self.target
    }

    /// Whether this chunk advances any subject.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.subjects.is_empty()
    }
}

/// One event from the shared catch-up scan, at its canonical
/// `(block_number, log_index)` position. `payload` is the family
/// adapter's decoded form; the coordinator only sequences it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolSyncEvent<E> {
    subject: PoolSubject,
    block_number: u64,
    log_index: u64,
    payload: E,
    discovers: Option<PoolSubject>,
}

impl<E> PoolSyncEvent<E> {
    /// An event for `subject` at one canonical position.
    #[must_use]
    pub const fn new(subject: PoolSubject, block_number: u64, log_index: u64, payload: E) -> Self {
        Self {
            subject,
            block_number,
            log_index,
            payload,
            discovers: None,
        }
    }

    /// This event also discovers `subject` (an `Initialize`-style
    /// creation): the coordinator registers it as `Pending` when the
    /// event is reached in canonical order.
    #[must_use]
    pub const fn with_discovery(mut self, subject: PoolSubject) -> Self {
        self.discovers = Some(subject);
        self
    }

    /// The pool the event names.
    #[must_use]
    pub const fn subject(&self) -> PoolSubject {
        self.subject
    }

    /// The block the event sits in.
    #[must_use]
    pub const fn block_number(&self) -> u64 {
        self.block_number
    }

    /// The log index inside its block.
    #[must_use]
    pub const fn log_index(&self) -> u64 {
        self.log_index
    }

    /// The decoded payload.
    #[must_use]
    pub const fn payload(&self) -> &E {
        &self.payload
    }

    /// The pool this event discovers, when it is a discovery event.
    #[must_use]
    pub const fn discovers(&self) -> Option<PoolSubject> {
        self.discovers
    }
}

/// One adapter scan's result: the sequenced events plus the ACTUAL lower
/// bound of the interval the adapter successfully scanned, when it states one.
/// The coordinator promotes this per-scan bound only after canonical-head
/// verification and a successful apply; the requested `after_block` is never
/// trusted as a genesis proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanReceipt<E> {
    events: Vec<PoolSyncEvent<E>>,
    scanned_from: Option<u64>,
}

impl<E> ScanReceipt<E> {
    /// A scan receipt stating the actual successful lower bound, when known.
    #[must_use]
    pub const fn new(events: Vec<PoolSyncEvent<E>>, scanned_from: Option<u64>) -> Self {
        Self {
            events,
            scanned_from,
        }
    }

    /// The actual lower bound of the interval this scan successfully covered.
    #[must_use]
    pub const fn scanned_from(&self) -> Option<u64> {
        self.scanned_from
    }

    /// The sequenced events the scan produced.
    #[must_use]
    pub fn events(&self) -> &[PoolSyncEvent<E>] {
        &self.events
    }

    /// Consume the receipt into its events.
    #[must_use]
    pub fn into_events(self) -> Vec<PoolSyncEvent<E>> {
        self.events
    }

    /// Consume the receipt into its events and actual scanned lower bound.
    #[must_use]
    pub fn into_parts(self) -> (Vec<PoolSyncEvent<E>>, Option<u64>) {
        (self.events, self.scanned_from)
    }
}

/// One pool's snapshot as read by an adapter at the pin it actually
/// used. The coordinator refuses any read whose `pin_used` differs from
/// the batch pin it selected (ADR-119 D2): a snapshot must be atomic at
/// one `(block_number, block_hash)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRead<S> {
    subject: PoolSubject,
    pin_used: BlockCoordinate,
    payload: S,
}

impl<S> SnapshotRead<S> {
    /// A snapshot read of `subject` taken at `pin_used`.
    #[must_use]
    pub const fn new(subject: PoolSubject, pin_used: BlockCoordinate, payload: S) -> Self {
        Self {
            subject,
            pin_used,
            payload,
        }
    }

    /// The pool that was read.
    #[must_use]
    pub const fn subject(&self) -> PoolSubject {
        self.subject
    }

    /// The explicit pin the read actually used.
    #[must_use]
    pub const fn pin_used(&self) -> BlockCoordinate {
        self.pin_used
    }

    /// The family snapshot payload.
    #[must_use]
    pub const fn payload(&self) -> &S {
        &self.payload
    }
}

/// Why an adapter call failed. `PrunedState` and
/// `EventRangeUnavailable` are the typed, scoped failures of ADR-119
/// D9; anything else is the adapter's own refusal text.
#[derive(Debug, Error)]
pub enum AdapterError {
    /// Historical state at the pin is unavailable (past the pruning
    /// window): the in-flight batch aborts uncommitted and retries at a
    /// fresh head.
    #[error("historical state unavailable at the pin (pruned)")]
    PrunedState,
    /// The event range a catch-up scan needs is no longer available:
    /// the snapshotted pools it served go to `ResnapshotRequired`.
    #[error("event range unavailable for catch-up")]
    EventRangeUnavailable,
    /// Canonical block/hash acquisition failed (transport, timeout, or no
    /// canonical block response).
    #[error("canonical block information unavailable")]
    CanonicalUnavailable,
    /// The RPC endpoint's chain id differs from the exchange's chain.
    #[error("RPC endpoint chain id differs from the exchange chain")]
    WrongChain,
    /// Any other adapter failure, carrying its message.
    #[error("adapter failure: {0}")]
    Other(String),
}

/// The coordinator's refusals. A snapshot batch that aborts for
/// pruning or a persist failure is not an error — it is a
/// [`StepOutcome::SnapshotAborted`] the loop retries — while a pin
/// mismatch, a reorged pin, a stale pin, or a wrong subject set refuses
/// loudly after the batch has been returned to pending uncommitted.
#[derive(Debug, Error)]
pub enum CoordinatorError {
    /// The cursor store refused.
    #[error(transparent)]
    Store(#[from] PoolSyncError),
    /// The database refused outside a pool-sync door (the transaction
    /// door's own open or commit).
    #[error(transparent)]
    Db(#[from] DbError),
    /// The coordinator's held projection fence or run record refused.
    #[error(transparent)]
    Fence(#[from] SyncError),
    /// An adapter call failed outside the scoped retry cases.
    #[error(transparent)]
    Adapter(#[from] AdapterError),
    /// The coordinator was handed a zero snapshot batch limit.
    #[error("pool sync coordinator batch limit is zero")]
    ZeroBatchLimit,
    /// The fresh pin predates a pending pool's discarded event (or the
    /// catch-up head just reached): snapshotting there would lose the
    /// event's transition (ADR-119 D5).
    #[error(
        "snapshot pin {pin} is behind required block {required_block} (discarded pending events / catch-up head); refusing to snapshot behind a discard"
    )]
    StalePin {
        /// The pin the adapter selected.
        pin: BlockCoordinate,
        /// The smallest block the pin may name.
        required_block: u64,
    },
    /// An adapter read a pool at a different pin than the batch pin the
    /// coordinator selected: the batch is not atomic at one coordinate.
    #[error("adapter read at {actual} instead of the coordinator pin {expected}")]
    PinMismatch {
        /// The pin the coordinator selected.
        expected: BlockCoordinate,
        /// The pin a read actually used.
        actual: BlockCoordinate,
    },
    /// The canonical hash at the pin's block changed before commit: the
    /// whole batch aborted uncommitted (ADR-119 D7).
    #[error("pin reorged before commit: pin {pin}, canonical hash at its block is {actual}")]
    PinReorg {
        /// The pin selected at batch start.
        pin: BlockCoordinate,
        /// The canonical hash now observed at the pin's block.
        actual: B256,
    },
    /// Snapshot reads named a subject set other than the batch.
    #[error("snapshot reads do not name exactly the batch subjects")]
    SnapshotSubjectsMismatch,
    /// The exchange carries unadopted legacy evidence and must refuse to scan.
    #[error("legacy_adoption_required: exchange {exchange_id} has unadopted legacy evidence; run `degenbot pool adopt-legacy` or `degenbot pool adopt-legacy --resnapshot-unresolved`")]
    LegacyAdoptionRequired {
        /// The `exchanges.id`.
        exchange_id: i64,
    },
    /// The stored adopted legacy baseline is durably invalidated.
    #[error("legacy_baseline_invalidated: exchange {exchange_id} legacy baseline at block {block} is invalidated; run `degenbot pool adopt-legacy --resnapshot-unresolved`")]
    LegacyBaselineInvalidated {
        /// The `exchanges.id`.
        exchange_id: i64,
        /// The invalidated baseline block.
        block: u64,
    },
    /// The legacy baseline block is at or below the family discovery lookback,
    /// so anchoring would force a block-0 scan/genesis claim.
    #[error("anchor_within_lookback: legacy baseline block {baseline_block} is at or below family discovery lookback {lookback}")]
    AnchorWithinLookback {
        /// The baseline block.
        baseline_block: u64,
        /// The family discovery lookback.
        lookback: u64,
    },
    /// Live canonical verification of the legacy baseline was unavailable or
    /// the endpoint was the wrong chain: typed refusal/abort with zero writes.
    #[error("legacy baseline verification {outcome} at block {block} for exchange {exchange_id}: {reason}")]
    LegacyBaselineUnverified {
        /// The `exchanges.id`.
        exchange_id: i64,
        /// The baseline block.
        block: u64,
        /// The six-value verification outcome spelling.
        outcome: &'static str,
        /// The underlying refusal detail.
        reason: String,
    },
    /// `run_until_complete` spent its step budget without derived
    /// completeness.
    #[error("pool sync did not complete within {max_steps} steps; report {report:?}")]
    Incomplete {
        /// The step budget that was spent.
        max_steps: usize,
        /// The derived report at exhaustion.
        report: SyncReportView,
    },
}

/// Why a pool was marked `ResnapshotRequired` by the coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResnapshotReason {
    /// A stored snapshot or synced-through hash is no longer the
    /// canonical hash at its block (ADR-119 D7).
    OrphanedHash,
    /// An event arrived after coverage had advanced past its position
    /// without having been applied (ADR-119 D4): applying it late would
    /// double-count, so the pool resnapshots instead.
    LateEventArrival,
    /// The shared event range the pool needs is unavailable (D9).
    EventRangeUnavailable,
    /// The pool's stored snapshot or synced-through coordinate names a
    /// block ABOVE the canonical head the pass selected: the branch that
    /// wrote it is no longer the canonical one, so the coordinate cannot
    /// be verified — or even read — at all (D7, B4-C1).
    OrphanedAboveHead,
    /// A crashed predecessor left the pool in `Snapshotting`.
    StaleSnapshotting,
    /// A live cursor's snapshot/synced coordinate is below the adopted legacy
    /// baseline or at/below the family lookback: excluded defensively.
    BaselineFloorExcluded,
    /// The pool's snapshot batch aborted (see [`AbortReason`]).
    BatchAborted(AbortReason),
}

/// Why a snapshot batch aborted uncommitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AbortReason {
    /// A read hit pruned historical state at the pin (D9).
    PrunedState,
    /// A read used a pin other than the batch pin (D2).
    PinMismatch {
        /// The pin a read actually used.
        actual: BlockCoordinate,
    },
    /// The reads named the wrong subjects.
    SnapshotSubjectsMismatch,
    /// The pin's hash was no longer canonical before commit (D7).
    PinReorg {
        /// The canonical hash now observed at the pin's block.
        actual: B256,
    },
    /// Persisting the reads failed.
    PersistFailed(String),
}

/// One entry in the coordinator's sequencing trace: the durable,
/// testable record of why every event was applied, discarded, or
/// skipped, and when each batch committed or aborted (ADR-119
/// acceptance examples 5/8 read this trace).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoordinatorTrace {
    /// A catch-up pass selected this fresh head.
    CatchUpHeadSelected {
        /// The head coverage was advanced toward.
        head: BlockCoordinate,
    },
    /// An event was applied: strictly after the pool's cursor (D4).
    EventApplied {
        /// The pool the event named.
        subject: PoolSubject,
        /// The event block.
        block_number: u64,
        /// The event log index.
        log_index: u64,
    },
    /// A delivery older than the receipt retention window could not be
    /// verified either way, so it was treated as a duplicate and skipped
    /// (ADR-119 D4, deliberately narrowed to a bounded window: receipts
    /// older than `RECEIPT_RETENTION_BLOCKS` behind coverage are pruned,
    /// and an unverifiable position is never promoted to a late arrival).
    EventUnverifiableSkipped {
        /// The pool the event named.
        subject: PoolSubject,
        /// The event block.
        block_number: u64,
        /// The event log index.
        log_index: u64,
    },
    /// A duplicate delivery changed nothing (D4).
    EventDuplicateSkipped {
        /// The pool the event named.
        subject: PoolSubject,
        /// The event block.
        block_number: u64,
        /// The event log index.
        log_index: u64,
    },
    /// An event at or before the snapshot coordinate: already reflected
    /// in the committed snapshot state (D3/D4).
    EventAlreadyReflected {
        /// The pool the event named.
        subject: PoolSubject,
        /// The event block.
        block_number: u64,
        /// The event log index.
        log_index: u64,
    },
    /// An event for a pending pool was discarded; the pool's next
    /// snapshot pin is at or after this block, so the snapshot includes
    /// the event's effect (D5/D6).
    EventDiscardedForPending {
        /// The pending pool the event named.
        subject: PoolSubject,
        /// The event block.
        block_number: u64,
        /// The event log index.
        log_index: u64,
    },
    /// A pending-discard guard died with the branch that recorded it
    /// (B5-C1): its height is above the head this pass selected, or the
    /// pool's own stored hashes are noncanonical. The pool's next pin is
    /// bounded only by the discards the canonical sequence still requires.
    DiscardedThroughInvalidated {
        /// The pool the guard named.
        subject: PoolSubject,
        /// The discarded block the guard used to require the pin to reach.
        block_number: u64,
    },
    /// A discovery event registered a new `Pending` pool (D6).
    PoolDiscovered {
        /// The newly registered pool.
        subject: PoolSubject,
    },
    /// An event arrived after coverage advanced past its position
    /// without being applied; its pool goes to `ResnapshotRequired`
    /// instead of applying it late (ADR-119 D4).
    EventLateArrivalResnapshotRequired {
        /// The pool the event named.
        subject: PoolSubject,
        /// The event block.
        block_number: u64,
        /// The event log index.
        log_index: u64,
    },
    /// Pools moved to `ResnapshotRequired`, with the reason.
    PoolsMarkedResnapshotRequired {
        /// The pools marked.
        subjects: Vec<PoolSubject>,
        /// Why they were marked.
        reason: ResnapshotReason,
    },
    /// Coverage advanced for pools the scan may not have touched (D3).
    CoverageAdvanced {
        /// The coordinate coverage reached.
        through: BlockCoordinate,
        /// The pools advanced.
        subjects: Vec<PoolSubject>,
    },
    /// A snapshot batch committed atomically at its pin (D2/D3).
    SnapshotCommitted {
        /// The batch pin.
        pin: BlockCoordinate,
        /// The pools committed.
        subjects: Vec<PoolSubject>,
    },
    /// A catch-up pass drew a head whose block hash it could not verify
    /// before any of its events committed. The chunk aborts with nothing
    /// written and NO existing evidence invalidated (acceptance example
    /// 15, B4-S1): the head's own freshness says nothing about any pool's
    /// stored coordinates, so the next pass's stored-coordinate scan
    /// decides which pools are actually orphaned.
    CatchUpHeadUnverified {
        /// The head that could not be verified.
        head: BlockCoordinate,
    },
    /// A snapshot batch aborted uncommitted and returned to pending.
    /// The empty-live discovery scan was REFUSED because the node no longer
    /// serves the creation range, so nothing could be discovered.
    DiscoveryRangeUnavailable {
        /// The head the refused scan was pinned at.
        head: BlockCoordinate,
    },
    SnapshotBatchAborted {
        /// The batch pin.
        pin: BlockCoordinate,
        /// The pools returned to pending.
        subjects: Vec<PoolSubject>,
        /// Why the batch aborted.
        reason: AbortReason,
    },
}

/// What one serialized coordinator step did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    /// Catch-up ran to a fresh head and no pool was pending.
    CaughtUpOnly {
        /// The head coverage reached.
        head: BlockCoordinate,
    },
    /// One bounded batch snapshotted and committed at a fresh pin.
    Snapshotted {
        /// The batch pin.
        pin: BlockCoordinate,
        /// The pools committed.
        subjects: Vec<PoolSubject>,
    },
    /// One batch aborted uncommitted (pruning or a persist failure) and
    /// will retry at a fresh head; previously committed batches are
    /// untouched (D9).
    SnapshotAborted {
        /// The batch pin.
        pin: BlockCoordinate,
        /// Why the batch aborted.
        reason: AbortReason,
    },
}

/// The coordinator's view of one stored cursor: the fields sequencing
/// decisions read, detached from the store representation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCursor {
    subject: PoolSubject,
    state: PoolSyncState,
    snapshot: Option<BlockCoordinate>,
    synced_through: Option<BlockCoordinate>,
}

impl StoredCursor {
    /// A cursor view for `subject`.
    #[must_use]
    pub const fn new(
        subject: PoolSubject,
        state: PoolSyncState,
        snapshot: Option<BlockCoordinate>,
        synced_through: Option<BlockCoordinate>,
    ) -> Self {
        Self {
            subject,
            state,
            snapshot,
            synced_through,
        }
    }

    /// The pool this cursor belongs to.
    #[must_use]
    pub const fn subject(&self) -> PoolSubject {
        self.subject
    }

    /// The pool's sync state.
    #[must_use]
    pub const fn state(&self) -> PoolSyncState {
        self.state
    }

    /// Where the pool's committed state was read, when it has one.
    #[must_use]
    pub const fn snapshot(&self) -> Option<BlockCoordinate> {
        self.snapshot
    }

    /// The pool's coverage coordinate, when catch-up has stated one.
    #[must_use]
    pub const fn synced_through(&self) -> Option<BlockCoordinate> {
        self.synced_through
    }
}

/// The derived sync report for the coordinator's exchange (ADR-119
/// D8), read from the registered subject union on every call: pending,
/// missing-cursor, incomplete counts and minimum coverage, never an
/// exchange-wide stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncReportView {
    exchange_id: i64,
    total: u64,
    pending: u64,
    missing_cursor: u64,
    snapshotting: u64,
    catching_up: u64,
    ready: u64,
    resnapshot_required: u64,
    min_synced_through: Option<BlockCoordinate>,
}

impl SyncReportView {
    /// A report view assembled from one derived read.
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "the derived report states every count its readers name; a builder would hide the field set"
    )]
    pub const fn new(
        exchange_id: i64,
        total: u64,
        pending: u64,
        missing_cursor: u64,
        snapshotting: u64,
        catching_up: u64,
        ready: u64,
        resnapshot_required: u64,
        min_synced_through: Option<BlockCoordinate>,
    ) -> Self {
        Self {
            exchange_id,
            total,
            pending,
            missing_cursor,
            snapshotting,
            catching_up,
            ready,
            resnapshot_required,
            min_synced_through,
        }
    }

    /// Assemble the view from the db lane's derived report.
    #[must_use]
    pub fn from_db_report(report: &PoolSyncReport) -> Self {
        Self::new(
            report.exchange_id(),
            report.total(),
            report.pending(),
            report.missing_cursor(),
            report.snapshotting(),
            report.catching_up(),
            report.ready(),
            report.resnapshot_required(),
            report.min_synced_through(),
        )
    }

    /// The `exchanges.id` this report summarizes.
    #[must_use]
    pub const fn exchange_id(&self) -> i64 {
        self.exchange_id
    }

    /// Every registered pool subject for the exchange.
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.total
    }

    /// Pools in the initial `Pending` state, including cursor-less subjects.
    #[must_use]
    pub const fn pending(&self) -> u64 {
        self.pending
    }

    /// Registered subjects with no cursor row (also counted in `pending`).
    #[must_use]
    pub const fn missing_cursor(&self) -> u64 {
        self.missing_cursor
    }

    /// Pools inside an in-flight snapshot batch (`Snapshotting`).
    #[must_use]
    pub const fn snapshotting(&self) -> u64 {
        self.snapshotting
    }

    /// Pools committed but not yet caught up to the current target.
    #[must_use]
    pub const fn catching_up(&self) -> u64 {
        self.catching_up
    }

    /// Pools snapshot-committed at the current target (`Ready`).
    #[must_use]
    pub const fn ready(&self) -> u64 {
        self.ready
    }

    /// Pools whose committed evidence is no longer usable.
    #[must_use]
    pub const fn resnapshot_required(&self) -> u64 {
        self.resnapshot_required
    }

    /// Pools that still block completeness: every registered subject that
    /// is not `Ready` (including cursor-less subjects).
    #[must_use]
    pub const fn incomplete_count(&self) -> u64 {
        self.total - self.ready
    }

    /// The smallest synced-through coordinate, or `None` when any registered
    /// subject is not live or states no coverage yet (or none is registered).
    #[must_use]
    pub const fn min_synced_through(&self) -> Option<BlockCoordinate> {
        self.min_synced_through
    }

    /// Whether the exchange is complete for `target` (ADR-119 D8): a
    /// legitimately empty exchange is complete once discovery has passed the
    /// caller's checks, while a non-empty exchange has no incomplete pool and its
    /// minimum coverage reaches the target.
    #[must_use]
    pub fn is_complete_for(&self, target: BlockCoordinate) -> bool {
        if self.total == 0 {
            return true;
        }
        self.incomplete_count() == 0
            && self
                .min_synced_through
                .is_some_and(|minimum| minimum.reaches(target))
    }
}

/// The durable cursor transitions the coordinator drives. Implementations
/// refuse a transition the state machine does not admit (ADR-119 D1):
/// the coordinator is the only caller that sequences legal orders, and
/// the store is the backstop, never a second sequencing authority.
pub trait PoolSyncStore {
    /// Register pools as `Pending` (idempotent). Returns how many
    /// rows were newly inserted.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for a subject the store does not know.
    fn register(&mut self, subjects: &[PoolSubject]) -> Result<u64, PoolSyncError>;

    /// Read the cursors of the named subjects that are registered.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] when a stored row does not decode.
    fn cursors_among(&self, subjects: &[PoolSubject]) -> Result<Vec<StoredCursor>, PoolSyncError>;

    /// The next bounded snapshot batch: `Pending` /
    /// `ResnapshotRequired` subjects in stable order.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for a zero limit or a decode failure.
    fn pending_batch(&self, limit: usize) -> Result<Vec<PoolSubject>, PoolSyncError>;

    /// Move a batch into `Snapshotting` in one transaction.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for the refused subject; nothing moves.
    fn begin_snapshot(&mut self, subjects: &[PoolSubject]) -> Result<u64, PoolSyncError>;

    /// Commit one snapshot batch at `pin`: snapshot and synced-through
    /// coordinates become the pin, state becomes `CatchingUp`.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for the refused subject; nothing commits.
    fn commit_snapshot(
        &mut self,
        pin: BlockCoordinate,
        subjects: &[PoolSubject],
    ) -> Result<u64, PoolSyncError>;

    /// Advance synced-through coverage to `through`, including pools
    /// no event touched; pools reaching `target` become `Ready`.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for a regression, conflict, or uncommitted
    /// subject; nothing advances.
    fn advance_coverage(
        &mut self,
        subjects: &[PoolSubject],
        through: BlockCoordinate,
        target: BlockCoordinate,
    ) -> Result<u64, PoolSyncError>;

    /// Mark pools `ResnapshotRequired` (their coordinates stay as
    /// evidence until a fresh snapshot overwrites them).
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for a `Pending` subject (nothing committed
    /// to invalidate).
    fn mark_resnapshot_required(&mut self, subjects: &[PoolSubject]) -> Result<u64, PoolSyncError>;

    /// The derived report for the exchange, read fresh.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] on a decode or underlying failure.
    fn report(&self) -> Result<SyncReportView, PoolSyncError>;

    /// Every subject the store persists, so a restart resumes from
    /// durable rows instead of a caller-remembered list (ADR-119 D9).
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] on a decode or underlying failure.
    fn subjects(&self) -> Result<Vec<PoolSubject>, PoolSyncError>;

    /// Every live (`CatchingUp` / `Ready`) cursor for this exchange. The
    /// default keeps small/fake stores simple; indexed stores scope this to
    /// live rows instead of materializing every cursor on each step.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] on a decode or underlying failure.
    fn live_cursors(&self) -> Result<Vec<StoredCursor>, PoolSyncError> {
        let subjects = self.subjects()?;
        Ok(self
            .cursors_among(&subjects)?
            .into_iter()
            .filter(|cursor| {
                matches!(
                    cursor.state(),
                    PoolSyncState::CatchingUp | PoolSyncState::Ready
                )
            })
            .collect())
    }

    /// Subjects a crashed predecessor left in `Snapshotting`.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] on a decode or underlying failure.
    fn stale_snapshotting(&self) -> Result<Vec<PoolSubject>, PoolSyncError> {
        let subjects = self.subjects()?;
        Ok(self
            .cursors_among(&subjects)?
            .into_iter()
            .filter(|cursor| cursor.state() == PoolSyncState::Snapshotting)
            .map(|cursor| cursor.subject())
            .collect())
    }

    /// Whether one subject already has a durable cursor on this exchange.
    /// Discovery identity checks use a point lookup instead of loading every
    /// registered subject into process memory.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] on a decode or underlying failure.
    fn contains_subject(&self, subject: PoolSubject) -> Result<bool, PoolSyncError> {
        Ok(self.subjects()?.contains(&subject))
    }

    /// Whether the durable ADR-120 discovery-completeness fact
    /// (`exchange_discovery_state.covered_from_genesis`) is already recorded. This is
    /// separate from the scan-range frontier: a frontier never proves the
    /// earlier history was covered by itself.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] on a decode or underlying failure.
    fn discovery_covered_from_genesis(&self) -> Result<bool, PoolSyncError> {
        Ok(false)
    }

    /// The exchange's durable discovery/event scan frontier, or `None` when
    /// no verified scan has recorded one yet. Distinct from per-pool coverage
    /// and never a completeness stamp (ADR-119 amendment U4).
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] on a decode or underlying failure.
    fn scan_frontier(&self) -> Result<Option<ScanFrontier>, PoolSyncError>;

    /// The durable legacy adoption/resolution state of this exchange.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] on a decode or underlying failure.
    fn legacy_adoption(
        &self,
    ) -> Result<degenbot_db::discovery_coverage::LegacyAdoptionState, PoolSyncError> {
        Ok(degenbot_db::discovery_coverage::LegacyAdoptionState::none())
    }

    /// Durably mark this exchange's adopted legacy baseline invalidated after a
    /// canonical mismatch.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] when the store refuses the write.
    fn invalidate_legacy_baseline(&mut self) -> Result<(), PoolSyncError> {
        Err(PoolSyncError::Db(DbError::Decode(String::from(
            "this store cannot durably invalidate a legacy baseline",
        ))))
    }

    /// Classify `position` against `subject`'s durable receipts at its
    /// `synced_through` coordinate: the restart-surviving duplicate
    /// evidence (ADR-119 D4), narrowed to the bounded retention window.
    /// The store owns the classification; the coordinator only consumes
    /// it.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for an unknown subject or a decode failure.
    fn receipt_verdict(
        &self,
        subject: PoolSubject,
        position: EventPosition,
        synced_through: BlockCoordinate,
    ) -> Result<ReceiptVerdict, PoolSyncError>;

    /// Persist one batch's family rows AND commit the batch's cursor
    /// coordinates as one atomic unit: `persist` issues the family SQL
    /// through the connection the store hands it, then the cursor
    /// commit lands in the same transaction. A failure in either rolls
    /// both back, so a committed pool and its cursor cannot disagree
    /// (ADR-119 D2).
    ///
    /// # Errors
    ///
    /// [`CoordinatorError::Adapter`] when `persist` refuses, or
    /// [`CoordinatorError::Store`] when the cursor commit refuses;
    /// neither leaves a row behind.
    fn commit_snapshot_atomically(
        &mut self,
        pin: BlockCoordinate,
        subjects: &[PoolSubject],
        persist: &mut FamilyWrite<'_>,
    ) -> Result<u64, CoordinatorError>;

    /// Apply a batch of events' family effects, record their durable
    /// receipts, and advance the covered subjects' synced-through
    /// coordinate as ONE atomic unit (ADR-119 D4): a crash cannot leave an
    /// applied event without its receipt, and it cannot leave applied
    /// effects whose coverage never advanced (B2-S1). `coverage` is the
    /// coordinate the caller verified as canonical BEFORE this call.
    ///
    /// `discoveries` are subjects the applied events CREATE (an
    /// `Initialize`-style discovery): `apply` has just written their
    /// family rows, and the store registers them in this SAME
    /// transaction, after those writes and before any receipt (B4-C3).
    /// The registration door refuses a subject whose `pools` /
    /// `managed_pools` row does not exist, so a store that registered a
    /// discovery outside the transaction that created its row could never
    /// admit a newly discovered pool.
    ///
    /// `frontier` is the scan frontier this verified scan proves; when
    /// present it lands in the SAME transaction as the scan's family rows,
    /// receipts and coverage, including a no-event or empty-registry scan.
    ///
    /// # Errors
    ///
    /// [`CoordinatorError::Adapter`] when an apply refuses, or
    /// [`CoordinatorError::Store`] when a registration, receipt, coverage
    /// or frontier write refuses; none of them leaves anything behind.
    fn apply_events_atomically(
        &mut self,
        apply: &mut FamilyWrite<'_>,
        receipts: &[(PoolSubject, Vec<EventPosition>)],
        coverage: &CoverageAdvance,
        discoveries: &[PoolSubject],
        frontier: Option<&ScanFrontierAdvance>,
    ) -> Result<u64, CoordinatorError>;

    /// The chain id of the exchange this store serves (production fold path).
    ///
    /// # Errors
    ///
    /// The store's own failure.
    fn sync_chain_id(&self) -> Result<i64, PoolSyncError> {
        Ok(1)
    }

    /// Run one spooled scan window's commit fold inside a single
    /// writer-fenced transaction (ADR-119 W7/W8). The closure owns the
    /// transaction's work; the store owns opening, fencing, and committing it.
    ///
    /// # Errors
    ///
    /// The store's or adapter's refusal; the transaction rolls back.
    fn fold_atomically(
        &mut self,
        work: &mut dyn FnMut(&PoolSyncTransaction<'_>) -> Result<FoldOutcome, AdapterError>,
    ) -> Result<FoldOutcome, CoordinatorError> {
        let _ = work;
        Err(CoordinatorError::Adapter(AdapterError::Other(
            String::from("this store has no transaction connection to fold a scan window"),
        )))
    }
}

/// [`PoolSyncStore`] over [`PoolUpdaterDb`]'s cursor doors (the db
/// lane's v17 `pool_sync_cursors` store). The coordinator's known-
/// subject registry supplies enumeration — family adapters own listing
/// a family's pools — and every transition goes through the db doors,
/// which refuse edges the state machine does not admit.
#[derive(Debug)]
struct ReceiptCache {
    positions: BTreeSet<(PoolSubject, u64, u64)>,
    pools: Vec<i64>,
    managed_pools: Vec<i64>,
}

#[derive(Debug)]
pub struct DbPoolSyncStore<'db> {
    db: &'db PoolUpdaterDb<'db>,
    exchange_id: i64,
    receipt_cache: RefCell<Option<ReceiptCache>>,
    /// The coordinator run capability whose fences this store reconciles
    /// inside its atomic commits. `None` for the unfenced fixture/test store
    /// constructor; the coordinator entry always installs the admitted run.
    fence: Option<Rc<RefCell<PoolCoordinatorRun<'db>>>>,
}

impl<'db> DbPoolSyncStore<'db> {
    /// A store over `db` for one exchange.
    #[must_use]
    pub const fn new(db: &'db PoolUpdaterDb<'db>, exchange_id: i64) -> Self {
        Self {
            db,
            exchange_id,
            receipt_cache: RefCell::new(None),
            fence: None,
        }
    }

    /// A store whose atomic commits reconcile the pool coordinator's held
    /// projection fences before and after their relational work.
    #[must_use]
    pub(crate) fn new_fenced(
        db: &'db PoolUpdaterDb<'db>,
        exchange_id: i64,
        fence: Rc<RefCell<PoolCoordinatorRun<'db>>>,
    ) -> Self {
        Self {
            db,
            exchange_id,
            receipt_cache: RefCell::new(None),
            fence: Some(fence),
        }
    }

    /// Drop the scan-level receipt snapshot after any door that mutates
    /// receipts (snapshot commit, receipt record, resnapshot invalidation,
    /// coverage pruning). The next scan reloads it with one query.
    fn invalidate_receipt_cache(&self) {
        *self.receipt_cache.borrow_mut() = None;
    }

    /// Load the exchange's bounded receipt set and valid subject ids once for
    /// a scan, avoiding millions of per-event point queries.
    fn load_receipt_cache(&self) -> Result<(), PoolSyncError> {
        if self.receipt_cache.borrow().is_some() {
            return Ok(());
        }
        let positions = self.db.pool_sync_receipt_positions(self.exchange_id)?;
        let (pools, managed_pools) = self.db.pool_sync_exchange_subject_ids(self.exchange_id)?;
        *self.receipt_cache.borrow_mut() = Some(ReceiptCache {
            positions: positions.into_iter().collect(),
            pools,
            managed_pools,
        });
        Ok(())
    }

    /// The exchange this store serves.
    #[must_use]
    pub const fn exchange_id(&self) -> i64 {
        self.exchange_id
    }

    /// The configured chain of this store's exchange row.
    fn chain_id(&self) -> Result<i64, PoolSyncError> {
        self.db
            .exchange_chain_id(self.exchange_id)
            .map_err(PoolSyncError::Db)
    }
}

fn reconcile_store_fence(
    fence: Option<&Rc<RefCell<PoolCoordinatorRun<'_>>>>,
) -> Result<(), PoolSyncError> {
    if let Some(fence) = fence {
        fence.borrow().reconcile_guard()?;
    }
    Ok(())
}

#[cfg(test)]
std::thread_local! {
    static FENCE_FAULT_HOOK: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
}

#[cfg(test)]
pub(crate) fn arm_fence_fault_hook(hook: impl FnOnce() + 'static) {
    FENCE_FAULT_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(hook));
    });
}

#[cfg(test)]
pub(crate) fn clear_fence_fault_hook() {
    FENCE_FAULT_HOOK.with(|slot| {
        let _ = slot.borrow_mut().take();
    });
}

#[cfg(test)]
pub(crate) fn run_fence_fault_hook() {
    FENCE_FAULT_HOOK.with(|slot| {
        let hook = slot.borrow_mut().take();
        if let Some(hook) = hook {
            hook();
        }
    });
}

#[cfg(not(test))]
pub(crate) fn run_fence_fault_hook() {}

impl PoolSyncStore for DbPoolSyncStore<'_> {
    fn register(&mut self, subjects: &[PoolSubject]) -> Result<u64, PoolSyncError> {
        let fence = self.fence.as_ref();
        self.db.pool_sync_transaction(self.exchange_id, |tx| {
            reconcile_store_fence(fence)?;
            let moved = tx.register(subjects)?;
            run_fence_fault_hook();
            reconcile_store_fence(fence)?;
            Ok(moved)
        })
    }

    fn cursors_among(&self, subjects: &[PoolSubject]) -> Result<Vec<StoredCursor>, PoolSyncError> {
        let cursors = self
            .db
            .pool_sync_cursors_among(self.exchange_id, subjects)?;
        Ok(cursors
            .into_iter()
            .map(|cursor| {
                StoredCursor::new(
                    cursor.subject(),
                    cursor.state(),
                    cursor.snapshot(),
                    cursor.synced_through(),
                )
            })
            .collect())
    }

    fn pending_batch(&self, limit: usize) -> Result<Vec<PoolSubject>, PoolSyncError> {
        self.db.pending_pool_sync_batch(self.exchange_id, limit)
    }

    fn begin_snapshot(&mut self, subjects: &[PoolSubject]) -> Result<u64, PoolSyncError> {
        let fence = self.fence.as_ref();
        self.db.pool_sync_transaction(self.exchange_id, |tx| {
            reconcile_store_fence(fence)?;
            let moved = tx.begin_snapshot(subjects)?;
            run_fence_fault_hook();
            reconcile_store_fence(fence)?;
            Ok(moved)
        })
    }

    fn commit_snapshot(
        &mut self,
        pin: BlockCoordinate,
        subjects: &[PoolSubject],
    ) -> Result<u64, PoolSyncError> {
        self.invalidate_receipt_cache();
        let fence = self.fence.as_ref();
        self.db.pool_sync_transaction(self.exchange_id, |tx| {
            reconcile_store_fence(fence)?;
            let moved = tx.commit_snapshot(pin, subjects)?;
            run_fence_fault_hook();
            reconcile_store_fence(fence)?;
            Ok(moved)
        })
    }

    fn advance_coverage(
        &mut self,
        subjects: &[PoolSubject],
        through: BlockCoordinate,
        target: BlockCoordinate,
    ) -> Result<u64, PoolSyncError> {
        self.invalidate_receipt_cache();
        let fence = self.fence.as_ref();
        self.db.pool_sync_transaction(self.exchange_id, |tx| {
            reconcile_store_fence(fence)?;
            let moved = tx.advance_coverage(subjects, through, target)?;
            run_fence_fault_hook();
            reconcile_store_fence(fence)?;
            Ok(moved)
        })
    }

    fn mark_resnapshot_required(&mut self, subjects: &[PoolSubject]) -> Result<u64, PoolSyncError> {
        self.invalidate_receipt_cache();
        let fence = self.fence.as_ref();
        self.db.pool_sync_transaction(self.exchange_id, |tx| {
            reconcile_store_fence(fence)?;
            let moved = tx.mark_resnapshot_required(subjects)?;
            run_fence_fault_hook();
            reconcile_store_fence(fence)?;
            Ok(moved)
        })
    }

    fn report(&self) -> Result<SyncReportView, PoolSyncError> {
        Ok(SyncReportView::from_db_report(
            &self.db.pool_sync_report(self.exchange_id)?,
        ))
    }

    fn subjects(&self) -> Result<Vec<PoolSubject>, PoolSyncError> {
        self.db.pool_sync_subjects(self.exchange_id)
    }

    fn live_cursors(&self) -> Result<Vec<StoredCursor>, PoolSyncError> {
        let cursors = self.db.pool_sync_live_cursors(self.exchange_id)?;
        Ok(cursors
            .into_iter()
            .map(|cursor| {
                StoredCursor::new(
                    cursor.subject(),
                    cursor.state(),
                    cursor.snapshot(),
                    cursor.synced_through(),
                )
            })
            .collect())
    }

    fn stale_snapshotting(&self) -> Result<Vec<PoolSubject>, PoolSyncError> {
        self.db.pool_sync_stale_snapshotting(self.exchange_id)
    }

    fn contains_subject(&self, subject: PoolSubject) -> Result<bool, PoolSyncError> {
        self.db.pool_sync_has_cursor(self.exchange_id, subject)
    }

    fn discovery_covered_from_genesis(&self) -> Result<bool, PoolSyncError> {
        let chain_id = self.chain_id()?;
        self.db
            .exchange_discovered_from_genesis(chain_id, self.exchange_id)
            .map_err(PoolSyncError::Db)
    }

    fn scan_frontier(&self) -> Result<Option<ScanFrontier>, PoolSyncError> {
        let chain_id = self.chain_id()?;
        self.db
            .pool_sync_transaction::<Option<ScanFrontier>, PoolSyncError>(self.exchange_id, |tx| {
                tx.scan_frontier(chain_id)
            })
    }

    fn legacy_adoption(
        &self,
    ) -> Result<degenbot_db::discovery_coverage::LegacyAdoptionState, PoolSyncError> {
        let chain_id = self.chain_id()?;
        self.db
            .exchange_legacy_adoption_state(chain_id, self.exchange_id)
            .map_err(PoolSyncError::Db)
    }

    fn invalidate_legacy_baseline(&mut self) -> Result<(), PoolSyncError> {
        let chain_id = self.chain_id()?;
        let fence = self.fence.as_ref();
        let exchange_id = self.exchange_id;
        self.db
            .pool_sync_transaction::<(), PoolSyncError>(self.exchange_id, |tx| {
                reconcile_store_fence(fence)?;
                degenbot_db::discovery_coverage::mark_legacy_baseline_invalidated_on_conn(
                    tx.connection(),
                    chain_id,
                    exchange_id,
                )
                .map_err(PoolSyncError::Db)?;
                run_fence_fault_hook();
                reconcile_store_fence(fence)?;
                Ok(())
            })
    }

    fn receipt_verdict(
        &self,
        subject: PoolSubject,
        position: EventPosition,
        synced_through: BlockCoordinate,
    ) -> Result<ReceiptVerdict, PoolSyncError> {
        if i64::try_from(position.block_number()).is_err()
            || i64::try_from(position.log_index()).is_err()
        {
            return self.db.pool_sync_receipt_verdict(
                self.exchange_id,
                subject,
                position,
                synced_through,
            );
        }
        self.load_receipt_cache()?;
        let (valid, present) = {
            let cache = self.receipt_cache.borrow();
            let Some(cache) = cache.as_ref() else {
                return self.db.pool_sync_receipt_verdict(
                    self.exchange_id,
                    subject,
                    position,
                    synced_through,
                );
            };
            let valid = match subject {
                PoolSubject::Pool { id } => cache.pools.binary_search(&id).is_ok(),
                PoolSubject::ManagedPool { id } => cache.managed_pools.binary_search(&id).is_ok(),
            };
            let present =
                cache
                    .positions
                    .contains(&(subject, position.block_number(), position.log_index()));
            (valid, present)
        };
        if !valid {
            // Preserve the point door's exact UnknownSubject / WrongExchange
            // refusal for an unregistered subject (rare; valid scans hit the
            // exchange-scoped id cache above).
            return self.db.pool_sync_receipt_verdict(
                self.exchange_id,
                subject,
                position,
                synced_through,
            );
        }
        if present {
            return Ok(ReceiptVerdict::Present);
        }
        if position.block_number()
            >= degenbot_db::sync::receipt_retention_floor(synced_through.block_number())
        {
            Ok(ReceiptVerdict::Absent)
        } else {
            Ok(ReceiptVerdict::Pruned)
        }
    }

    fn commit_snapshot_atomically(
        &mut self,
        pin: BlockCoordinate,
        subjects: &[PoolSubject],
        persist: &mut FamilyWrite<'_>,
    ) -> Result<u64, CoordinatorError> {
        self.invalidate_receipt_cache();
        let fence = self.fence.as_ref();
        self.db.pool_sync_transaction(self.exchange_id, |tx| {
            if let Some(fence) = fence {
                fence.borrow().reconcile_guard()?;
            }
            persist(Some(tx.connection()))?;
            let committed = tx.commit_snapshot(pin, subjects)?;
            run_fence_fault_hook();
            if let Some(fence) = fence {
                fence.borrow().reconcile_guard()?;
            }
            Ok(committed)
        })
    }

    fn apply_events_atomically(
        &mut self,
        apply: &mut FamilyWrite<'_>,
        receipts: &[(PoolSubject, Vec<EventPosition>)],
        coverage: &CoverageAdvance,
        discoveries: &[PoolSubject],
        frontier: Option<&ScanFrontierAdvance>,
    ) -> Result<u64, CoordinatorError> {
        self.invalidate_receipt_cache();
        let chain_id = self.chain_id().map_err(CoordinatorError::Store)?;
        let fence = self.fence.as_ref();
        self.db.pool_sync_transaction(self.exchange_id, |tx| {
            if let Some(fence) = fence {
                fence.borrow().reconcile_guard()?;
            }
            apply(Some(tx.connection()))?;
            // B4-C3: the row the apply just wrote is what makes the
            // subject registrable, so the registration belongs to THIS
            // transaction — before any receipt names the new cursor.
            if !discoveries.is_empty() {
                tx.register(discoveries)?;
            }
            let mut recorded = 0;
            for (subject, positions) in receipts {
                recorded += tx.record_receipts(*subject, positions)?;
            }
            // The coverage advance lands in the SAME commit as the
            // effects and receipts it certifies (B2-S1).
            if !coverage.is_empty() {
                tx.advance_coverage(coverage.subjects(), coverage.through(), coverage.target())?;
            }
            // The verified scan frontier lands in the same commit as every
            // effect, receipt and coverage coordinate it proves.
            if let Some(advance) = frontier {
                tx.advance_scan_frontier(chain_id, advance)?;
            }
            run_fence_fault_hook();
            if let Some(fence) = fence {
                fence.borrow().reconcile_guard()?;
            }
            Ok(recorded)
        })
    }

    fn sync_chain_id(&self) -> Result<i64, PoolSyncError> {
        self.chain_id()
    }

    fn fold_atomically(
        &mut self,
        work: &mut dyn FnMut(&PoolSyncTransaction<'_>) -> Result<FoldOutcome, AdapterError>,
    ) -> Result<FoldOutcome, CoordinatorError> {
        self.invalidate_receipt_cache();
        let fence = self.fence.as_ref();
        let outcome = self
            .db
            .pool_sync_transaction::<FoldOutcome, CoordinatorError>(self.exchange_id, |tx| {
                if let Some(fence) = fence {
                    fence.borrow().reconcile_guard()?;
                }
                let outcome = work(tx)?;
                run_fence_fault_hook();
                if let Some(fence) = fence {
                    fence.borrow().reconcile_guard()?;
                }
                Ok(outcome)
            })?;
        self.invalidate_receipt_cache();
        Ok(outcome)
    }
}

/// A family's chain surface under the coordinator: fresh canonical
/// heads, one shared event scan, pinned snapshot reads, event applies,
/// and atomic snapshot persists. An adapter never transitions a pool,
/// advances a cursor, or discards an event (ADR-119 D1) — it returns
/// reads and applies effects the coordinator sequences, and every
/// snapshot read is handed the batch's explicit pin (D2), never a
/// block tag.
pub trait PoolSyncAdapter {
    /// The decoded event payload this family applies.
    type EventPayload: ScanSpoolCodec;
    /// The snapshot payload this family reads and persists.
    type SnapshotPayload;

    /// Select a fresh canonical head `(block_number, block_hash)`.
    ///
    /// # Errors
    ///
    /// [`AdapterError`] when the node cannot state a head.
    fn canonical_head(&mut self) -> Result<BlockCoordinate, AdapterError>;

    /// The canonical hash at `block_number`, for D7 verification of
    /// stored coordinates and batch pins.
    ///
    /// # Errors
    ///
    /// [`AdapterError`] when the node cannot state the block.
    fn canonical_hash_at(&mut self, block_number: u64) -> Result<B256, AdapterError>;

    /// The chain id the endpoint serves, when the adapter can state it. Used
    /// by legacy-baseline verification to distinguish `wrong_chain` from an
    /// unavailable canonical lookup (ADR-119 W2). The default keeps contract
    /// fakes simple.
    ///
    /// # Errors
    ///
    /// [`AdapterError::WrongChain`] or [`AdapterError::CanonicalUnavailable`]
    /// when the endpoint cannot state its chain id.
    fn endpoint_chain_id(&mut self) -> Result<Option<u64>, AdapterError> {
        Ok(None)
    }

    /// One shared scan of events up to `through`, in canonical order
    /// (the coordinator re-sorts defensively). Over-delivery is safe:
    /// the coordinator filters per pool by cursor.
    ///
    /// # Errors
    ///
    /// [`AdapterError::EventRangeUnavailable`] when the node no longer
    /// serves the range the snapshotted pools need (D9).
    fn scan_events(
        &mut self,
        after_block: u64,
        through: BlockCoordinate,
    ) -> Result<ScanReceipt<Self::EventPayload>, AdapterError>;

    /// The lowest block this adapter's successful scans have started at, or
    /// `None` before the first scan. Cumulative diagnostic record only:
    /// completion uses each scan's actual bound from the returned
    /// [`ScanReceipt`], promoted only after head verification and apply.
    fn scanned_from(&self) -> Option<u64>;

    /// Stream one explicit scan window into the ephemeral spool (ADR-119
    /// W7/W8). Returning `Some` selects the production streaming fold: no
    /// main-DB naming happens at scan time and the spool is folded one pool at
    /// a time inside the commit transaction. The default `None` keeps the
    /// legacy in-memory adapter path for contract fakes.
    ///
    /// # Errors
    ///
    /// [`AdapterError`] for the stream's refusals, including a broken subchunk
    /// continuity envelope.
    fn scan_window(
        &mut self,
        after_block: u64,
        through: BlockCoordinate,
        previous_boundary: Option<BlockCoordinate>,
        spool: &mut ScanSpool<Self::EventPayload>,
    ) -> Result<Option<u64>, AdapterError> {
        let _ = (after_block, through, previous_boundary, spool);
        Ok(None)
    }

    /// Resolve a spooled discovery candidate to its database subject inside the
    /// commit transaction, writing the family base row through the public
    /// on-connection door (ADR-119 W8).
    ///
    /// # Errors
    ///
    /// [`AdapterError`] when the candidate identity is unknown or the door
    /// refuses.
    fn fold_discovery(
        &mut self,
        candidate: &SpoolSubjectKey,
        payload: &Self::EventPayload,
        tx: &PoolSyncTransaction<'_>,
    ) -> Result<PoolSubject, AdapterError> {
        let _ = (candidate, payload, tx);
        Err(AdapterError::Other(String::from(
            "this adapter has no deferred discovery naming",
        )))
    }

    /// Fold one touched pool's applied event run on the transaction connection
    /// (ADR-119 W7). Production adapters load the base map through the typed
    /// on-connection map door, re-read the family marker as the fence, apply
    /// the run, and drop the map before the next pool.
    ///
    /// # Errors
    ///
    /// [`AdapterError`] when the family write or fence refuses.
    fn fold_subject_events(
        &mut self,
        subject: PoolSubject,
        events: &[PoolSyncEvent<Self::EventPayload>],
        floor_block: Option<u64>,
        tx: &PoolSyncTransaction<'_>,
    ) -> Result<(), AdapterError> {
        let _ = floor_block;
        for event in events {
            if event.subject() != subject {
                return Err(AdapterError::Other(format!(
                    "a fold run for {subject:?} carried an event for {:?}",
                    event.subject()
                )));
            }
            self.apply_event(event, Some(tx.connection()))?;
        }
        Ok(())
    }

    /// Promote adapter caches allocated inside a committed fold transaction.
    fn fold_committed(&mut self) {}

    /// Discard adapter caches allocated inside an aborted fold transaction.
    fn fold_aborted(&mut self) {}

    /// How far below the live coverage floor a catch-up scan rescans for
    /// creation events, or 0 when discovery is backed by enumeration.
    ///
    /// A family whose manager enumerates no pools (V4) must keep naming pools
    /// whose `Initialize` arrives after coverage passed its creation block.
    fn discovery_lookback_blocks(&self) -> u64 {
        0
    }

    /// Read every subject's snapshot at `pin` — each subcall pinned to
    /// that one block, the returned reads stating the pin actually
    /// used. Nothing read is visible until the coordinator commits.
    ///
    /// # Errors
    ///
    /// [`AdapterError::PrunedState`] when historical state at the pin
    /// is gone (D9): the batch aborts and retries at a fresh head.
    fn read_snapshot(
        &mut self,
        pin: BlockCoordinate,
        subjects: &[PoolSubject],
    ) -> Result<Vec<SnapshotRead<Self::SnapshotPayload>>, AdapterError>;

    /// Persist one batch's snapshot reads atomically (all rows or
    /// none): the family rows the cursor commit then names. Called by
    /// the coordinator only after pin and hash verification pass.
    ///
    /// # Errors
    ///
    /// [`AdapterError`] when the persist fails; the batch aborts
    /// uncommitted and previously committed batches are untouched.
    fn persist_snapshot(
        &mut self,
        pin: BlockCoordinate,
        reads: &[SnapshotRead<Self::SnapshotPayload>],
        family: Option<&Connection>,
    ) -> Result<(), AdapterError>;

    /// Apply one event the coordinator has sequenced as strictly
    /// post-cursor for its pool (D4). The coordinator calls this for
    /// each applied event exactly once per delivery.
    ///
    /// # Errors
    ///
    /// [`AdapterError`] when the family apply refuses the event.
    fn apply_event(
        &mut self,
        event: &PoolSyncEvent<Self::EventPayload>,
        family: Option<&Connection>,
    ) -> Result<(), AdapterError>;
}

/// One catch-up pass result: the fresh head selected for this step and
/// whether live coverage reached it (false when only one bounded chunk was
/// committed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CatchUpPass {
    head: BlockCoordinate,
    complete: bool,
}

/// The serialized pool sync coordinator for one exchange (ADR-119
/// D1/D5). Generic over the family adapter and the cursor store; the
/// production store is [`DbPoolSyncStore`].
pub struct PoolSyncCoordinator<A: PoolSyncAdapter, S: PoolSyncStore> {
    adapter: A,
    store: S,
    exchange_id: i64,
    batch_limit: usize,
    scan_chunk_blocks: u64,
    spool_memory_budget: usize,
    discarded_through: BTreeMap<PoolSubject, u64>,
    trace: Vec<CoordinatorTrace>,
    last_head: Option<BlockCoordinate>,
    /// Lower bound of scans whose head canonical-hash verification passed. An
    /// adapter's scan record stays provisional until promoted here.
    verified_scanned_from: Option<u64>,
    /// The legacy baseline verified canonical by this coordinator's latest
    /// catch-up pass (never reused across a pass without re-verification).
    verified_baseline_anchor: Option<VerifiedBaselineAnchor>,
    /// The scan floor the latest baseline-anchored catch-up pass used.
    baseline_scan_floor: Option<u64>,
    /// Whether the stored frontier was canonical-verified by the latest
    /// catch-up pass.
    last_frontier_canonical: bool,
    /// Whether the latest serialized step's catch-up pass reached its head
    /// instead of committing one bounded chunk.
    last_catch_up_complete: bool,
    /// The exchange identity progress events carry, when a driver attached one.
    progress: Option<ProgressIdentity>,
}

/// The baseline a coordinator pass verified as canonical and anchored on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VerifiedBaselineAnchor {
    block: u64,
    hash: B256,
    source: degenbot_db::discovery_coverage::LegacyBaselineSource,
    lookback: u64,
}

/// A live cursor is defensively excluded when either its snapshot or
/// synced-through coordinate lies below the adopted baseline block or at/below
/// the family discovery lookback: the baseline anchor must never lower the
/// scan to block 0 or skip its (C, baseline] range.
fn baseline_excludes_cursor(cursor: &StoredCursor, anchor: VerifiedBaselineAnchor) -> bool {
    [cursor.snapshot(), cursor.synced_through()]
        .into_iter()
        .flatten()
        .any(|coordinate| {
            let block = coordinate.block_number();
            block < anchor.block || block <= anchor.lookback
        })
}

impl<A: PoolSyncAdapter, S: PoolSyncStore> PoolSyncCoordinator<A, S> {
    /// A coordinator for one exchange over `known_subjects` (registered
    /// `Pending` idempotently) with a bounded snapshot batch size.
    /// Crash recovery reads the same subjects' stored cursors — resume
    /// is per-pool from evidence, never from an exchange restart (D9).
    ///
    /// # Errors
    ///
    /// [`CoordinatorError::ZeroBatchLimit`] for a zero batch limit, or
    /// the store's refusal to register a known subject.
    pub fn new(
        adapter: A,
        store: S,
        exchange_id: i64,
        batch_limit: usize,
        known_subjects: &[PoolSubject],
    ) -> Result<Self, CoordinatorError> {
        if batch_limit == 0 {
            return Err(CoordinatorError::ZeroBatchLimit);
        }
        let mut store = store;
        store.register(known_subjects)?;
        Ok(Self {
            adapter,
            store,
            exchange_id,
            batch_limit,
            scan_chunk_blocks: CATCH_UP_SCAN_CHUNK_BLOCKS,
            spool_memory_budget: DEFAULT_SPOOL_MEMORY_BUDGET,
            discarded_through: BTreeMap::new(),
            trace: Vec::new(),
            last_head: None,
            verified_scanned_from: None,
            verified_baseline_anchor: None,
            baseline_scan_floor: None,
            last_frontier_canonical: false,
            last_catch_up_complete: false,
            progress: None,
        })
    }

    /// Attach the exchange identity the console progress events name.
    #[must_use]
    pub fn with_progress_identity(
        mut self,
        chain_id: i64,
        exchange_id: i64,
        exchange: impl Into<String>,
    ) -> Self {
        self.progress = Some(ProgressIdentity::new(chain_id, exchange_id, exchange));
        self
    }

    /// Emit the durable derived counts after one coordinator step.
    pub(crate) fn emit_state(&self, view: &SyncReportView) {
        if let Some(progress) = &self.progress {
            progress.state(
                view.total(),
                view.ready(),
                view.pending(),
                view.incomplete_count(),
            );
        }
    }

    /// Emit that this exchange reached an idle canonical head.
    pub(crate) fn emit_idle(&self, head: u64) {
        if let Some(progress) = &self.progress {
            progress.idle(head);
        }
    }

    /// The exchange this coordinator serves.
    #[must_use]
    pub const fn exchange_id(&self) -> i64 {
        self.exchange_id
    }

    /// The bounded snapshot batch size.
    #[must_use]
    pub const fn batch_limit(&self) -> usize {
        self.batch_limit
    }

    /// The adapter.
    #[must_use]
    pub const fn adapter(&self) -> &A {
        &self.adapter
    }

    /// The adapter, mutably (test scripting and family state).
    pub fn adapter_mut(&mut self) -> &mut A {
        &mut self.adapter
    }

    /// Configure the coverage-advance commit window width (tests lower it to
    /// exercise multiple bounded windows; production uses
    /// [`CATCH_UP_SCAN_CHUNK_BLOCKS`]).
    #[must_use]
    pub const fn with_catch_up_chunk_blocks(mut self, blocks: u64) -> Self {
        self.scan_chunk_blocks = if blocks == 0 { 1 } else { blocks };
        self
    }

    /// The current coverage-advance commit window width.
    #[must_use]
    pub const fn catch_up_chunk_blocks(&self) -> u64 {
        self.scan_chunk_blocks
    }

    /// Configure the per-scan spool's fixed in-memory record budget (tests
    /// lower it to force temporary-storage overflow).
    #[must_use]
    pub const fn with_spool_memory_budget(mut self, records: usize) -> Self {
        self.spool_memory_budget = records;
        self
    }

    /// The configured per-scan spool in-memory record budget.
    #[must_use]
    pub const fn spool_memory_budget(&self) -> usize {
        self.spool_memory_budget
    }

    /// The store.
    #[must_use]
    pub const fn store(&self) -> &S {
        &self.store
    }

    /// The store, mutably.
    pub fn store_mut(&mut self) -> &mut S {
        &mut self.store
    }

    /// Consume the coordinator, returning the adapter and store
    /// (a simulated crash drops the coordinator, never the cursors).
    #[must_use]
    pub fn into_parts(self) -> (A, S) {
        (self.adapter, self.store)
    }

    /// The sequencing trace, in order.
    #[must_use]
    pub fn trace(&self) -> &[CoordinatorTrace] {
        &self.trace
    }

    /// Drain the sequencing trace this coordinator accumulated since the last
    /// drain. A continuous follower calls this after every step so its
    /// lifetime memory stays bounded; one-shot callers keep using
    /// [`Self::trace`] for the whole bounded run.
    #[must_use]
    pub fn drain_trace(&mut self) -> Vec<CoordinatorTrace> {
        std::mem::take(&mut self.trace)
    }

    /// The last canonical head a catch-up pass selected.
    #[must_use]
    pub const fn last_head(&self) -> Option<BlockCoordinate> {
        self.last_head
    }

    /// The lowest actual scanned lower bound from scan receipts that passed
    /// canonical-head verification and applied, or `None` before any verified
    /// scan. A refusal, head mismatch, or failed apply discards its receipt.
    #[must_use]
    pub const fn verified_scanned_from(&self) -> Option<u64> {
        self.verified_scanned_from
    }

    /// The durable legacy adoption/resolution state of this exchange.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] on a decode or store failure.
    pub fn legacy_baseline_state(
        &self,
    ) -> Result<degenbot_db::discovery_coverage::LegacyAdoptionState, PoolSyncError> {
        self.store.legacy_adoption()
    }

    /// Whether this coordinator pass verified and anchored a canonical legacy
    /// baseline, making forward discovery complete without a genesis claim.
    /// Evaluates the ADR-120 R3 four-condition predicate against this pass's
    /// live canonical verification result, the stored frontier, and the
    /// resolved target/head.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] on a decode or store failure.
    pub fn baseline_covered(
        &self,
        target: Option<BlockCoordinate>,
        head: BlockCoordinate,
    ) -> Result<bool, PoolSyncError> {
        let state = self.store.legacy_adoption()?;
        let Some(baseline) = state.baseline.as_ref() else {
            return Ok(false);
        };
        if !baseline.is_valid_stored() || state.adoption_required {
            return Ok(false);
        }
        let Some(anchor) = self.verified_baseline_anchor else {
            return Ok(false);
        };
        if anchor.block != baseline.block()
            || anchor.hash != baseline.hash()
            || anchor.source != baseline.source()
        {
            return Ok(false);
        }
        if baseline.block() <= anchor.lookback {
            return Ok(false);
        }
        let floor = anchor.block.saturating_sub(anchor.lookback);
        if self.baseline_scan_floor.is_none_or(|used| used < floor) {
            return Ok(false);
        }
        if !self.last_frontier_canonical {
            return Ok(false);
        }
        let Some(frontier) = self.store.scan_frontier()? else {
            return Ok(false);
        };
        if frontier.coordinate().block_number() < floor {
            return Ok(false);
        }
        let required = target.map_or(
            head.block_number(),
            degenbot_db::BlockCoordinate::block_number,
        );
        Ok(frontier.coordinate().block_number() >= required)
    }

    fn commit_verified_scan_from(&mut self, scanned_from: Option<u64>) {
        if let Some(bound) = scanned_from {
            self.verified_scanned_from = Some(
                self.verified_scanned_from
                    .map_or(bound, |lowest| lowest.min(bound)),
            );
        }
    }

    /// Register newly discovered pools as `Pending` and remember
    /// them for catch-up enumeration. Idempotent.
    ///
    /// # Errors
    ///
    /// [`CoordinatorError::Store`] when the store refuses a subject.
    pub fn register_discovered(
        &mut self,
        subjects: &[PoolSubject],
    ) -> Result<u64, CoordinatorError> {
        let inserted = self.store.register(subjects)?;
        Ok(inserted)
    }

    /// Return a crashed predecessor's stale `Snapshotting` pools to
    /// pending (via `ResnapshotRequired`, the store's only edge back;
    /// their coordinates stay as evidence). Call once at startup,
    /// before the first step, when this coordinator resumes an
    /// exchange another coordinator may have left mid-batch.
    ///
    /// # Errors
    ///
    /// [`CoordinatorError::Store`] when the store refuses.
    pub fn recover_stale_snapshotting(&mut self) -> Result<u64, CoordinatorError> {
        let stale: Vec<PoolSubject> = self.store.stale_snapshotting()?;
        if stale.is_empty() {
            return Ok(0);
        }
        let marked = self.store.mark_resnapshot_required(&stale)?;
        self.trace
            .push(CoordinatorTrace::PoolsMarkedResnapshotRequired {
                subjects: stale,
                reason: ResnapshotReason::StaleSnapshotting,
            });
        Ok(marked)
    }

    /// The derived report for this exchange, read fresh (D8).
    ///
    /// # Errors
    ///
    /// [`CoordinatorError::Store`] when the read fails.
    pub fn report(&self) -> Result<SyncReportView, CoordinatorError> {
        Ok(self.store.report()?)
    }

    /// One serialized step: catch every snapshotted pool up to a fresh
    /// canonical head through one shared scan, then snapshot one
    /// bounded pending batch at a fresh pin (ADR-119 D5). Catch-up
    /// completing before the pin is selected is what makes pending
    /// discards safe.
    ///
    /// # Errors
    ///
    /// [`CoordinatorError`] for a store refusal, a non-scoped adapter
    /// failure, a stale pin, a pin mismatch, or a reorged pin. A
    /// pruning or persist failure aborts only the in-flight batch
    /// (see [`StepOutcome::SnapshotAborted`]).
    pub fn step(&mut self) -> Result<StepOutcome, CoordinatorError> {
        let pass = self.catch_up_to_fresh_head()?;
        self.last_catch_up_complete = pass.complete;
        if !pass.complete {
            // A bounded catch-up chunk committed; snapshotting waits until the
            // live cohort reaches the fresh head so pending-discard ordering
            // (D5/D6) keeps naming every pending pool after the last scan.
            return Ok(StepOutcome::CaughtUpOnly { head: pass.head });
        }
        let pending = self.store.pending_batch(self.batch_limit)?;
        if pending.is_empty() {
            return Ok(StepOutcome::CaughtUpOnly { head: pass.head });
        }
        self.snapshot_batch(pass.head, pending)
    }

    /// Whether the latest serialized step's catch-up pass reached its head.
    /// Drivers use this to keep stepping through bounded catch-up chunks before
    /// treating an unreconciled candidate set as terminal discovery failure.
    #[must_use]
    pub const fn catch_up_complete(&self) -> bool {
        self.last_catch_up_complete
    }

    /// Run serialized steps until the derived report is complete for
    /// the last catch-up head (D8), recovering stale `Snapshotting`
    /// pools first. An exchange registering no pool returns its empty
    /// report at once.
    ///
    /// # Errors
    ///
    /// [`CoordinatorError::Incomplete`] when `max_steps` steps pass
    /// without completeness (a permanently pruned pin or an idle
    /// chain head that never advances past a snapshot pin needs a
    /// larger budget or a new head, and says so), or any step error.
    pub fn run_until_complete(
        &mut self,
        max_steps: usize,
    ) -> Result<SyncReportView, CoordinatorError> {
        self.recover_stale_snapshotting()?;
        for _ in 0..max_steps {
            self.step()?;
            let report = self.store.report()?;
            if report.total() == 0 {
                return Ok(report);
            }
            if self
                .last_head
                .is_some_and(|head| report.is_complete_for(head))
            {
                return Ok(report);
            }
        }
        Err(CoordinatorError::Incomplete {
            max_steps,
            report: self.store.report()?,
        })
    }

    /// Partition snapshotted cursors into the live set catch-up may
    /// advance: pools a reorg orphaned (D7) or whose stored evidence is
    /// partial (D9) are marked `ResnapshotRequired` and excluded.
    ///
    /// `head` is the canonical head this pass selected. A coordinate
    /// ABOVE it names a block the canonical branch no longer reaches,
    /// which is a rewind of the branch that wrote it — so it is
    /// classified as orphaned BEFORE any hash is requested. The adapter
    /// cannot answer for a block that is gone, and a coordinate left
    /// live would later conflict with the lower head (B4-C1).
    fn live_cursors_after_reorg_scan(
        &mut self,
        mut cursors: Vec<StoredCursor>,
        head: BlockCoordinate,
    ) -> Result<Vec<StoredCursor>, CoordinatorError> {
        // B5-C1: a discard guard says a pin must not fall behind an event
        // delivered by the branch that recorded it. A height ABOVE the head
        // this pass selected cannot be on that branch any more, so the
        // selected head alone kills the guard — no live cursor has to sit
        // above the height to prove the rewind. Deciding it from stored
        // cursors left a guard alive after a chunk rolled back its coverage,
        // and the next step refused a valid canonical pin as `StalePin`
        // for a branch nothing was on. Guards at or below the head bound a
        // pin the same canonical sequence still requires.
        let abandoned: Vec<(PoolSubject, u64)> = self
            .discarded_through
            .iter()
            .filter(|(_, discarded)| **discarded > head.block_number())
            .map(|(subject, discarded)| (*subject, *discarded))
            .collect();
        for (subject, block_number) in abandoned {
            self.discarded_through.remove(&subject);
            self.trace
                .push(CoordinatorTrace::DiscardedThroughInvalidated {
                    subject,
                    block_number,
                });
        }
        let above_head: BTreeSet<PoolSubject> = cursors
            .iter()
            .filter(|cursor| {
                [cursor.snapshot(), cursor.synced_through()]
                    .into_iter()
                    .flatten()
                    .any(|coordinate| coordinate.block_number() > head.block_number())
            })
            .map(StoredCursor::subject)
            .collect();
        if !above_head.is_empty() {
            // B4-C2: a pending-discard guard records that a pin must not
            // fall behind an event of THIS branch. The branch is gone, so
            // the guards it justified go with it — only a discard the same
            // canonical sequence still requires survives (see
            // `snapshot_batch`).
            self.discarded_through.clear();
            let subjects: Vec<PoolSubject> = above_head.iter().copied().collect();
            self.store.mark_resnapshot_required(&subjects)?;
            self.trace
                .push(CoordinatorTrace::PoolsMarkedResnapshotRequired {
                    subjects,
                    reason: ResnapshotReason::OrphanedAboveHead,
                });
            cursors.retain(|cursor| !above_head.contains(&cursor.subject()));
        }
        // D7: a stored coordinate whose hash is no longer canonical at
        // its block was orphaned by a reorg; its pool resnapshots, its
        // canonical siblings are untouched.
        let mut orphaned: Vec<PoolSubject> = Vec::new();
        // Every legacy cursor often shares the same snapshot/coverage block, so
        // querying the canonical hash per cursor turns one block's check into
        // millions of identical RPC reads. Cache one observation per block
        // number for this scan; a different block still gets its own lookup and
        // a differing hash still orphans that block's cursors.
        let mut canonical_by_block: BTreeMap<u64, B256> = BTreeMap::new();
        for cursor in &cursors {
            for coordinate in [cursor.snapshot(), cursor.synced_through()]
                .into_iter()
                .flatten()
            {
                let block_number = coordinate.block_number();
                let canonical = if let Some(known) = canonical_by_block.get(&block_number) {
                    *known
                } else {
                    let observed = self.adapter.canonical_hash_at(block_number)?;
                    canonical_by_block.insert(block_number, observed);
                    observed
                };
                if canonical != coordinate.block_hash() {
                    orphaned.push(cursor.subject());
                    break;
                }
            }
        }
        if !orphaned.is_empty() {
            // B5-C1: a pool whose stored hashes are noncanonical sits on an
            // abandoned branch too, so a discard guard recorded for it
            // bounded that branch and dies with it.
            for subject in &orphaned {
                if let Some(block_number) = self.discarded_through.remove(subject) {
                    self.trace
                        .push(CoordinatorTrace::DiscardedThroughInvalidated {
                            subject: *subject,
                            block_number,
                        });
                }
            }
            self.store.mark_resnapshot_required(&orphaned)?;
            self.trace
                .push(CoordinatorTrace::PoolsMarkedResnapshotRequired {
                    subjects: orphaned.clone(),
                    reason: ResnapshotReason::OrphanedHash,
                });
            cursors.retain(|cursor| !orphaned.contains(&cursor.subject()));
        }
        // A snapshotted pool stating no synced-through coordinate has
        // inconsistent evidence: resnapshot rather than guess (D9).
        let mut inconsistent: Vec<PoolSubject> = Vec::new();
        let mut live: Vec<StoredCursor> = Vec::new();
        for cursor in cursors {
            if cursor.synced_through().is_none() || cursor.snapshot().is_none() {
                inconsistent.push(cursor.subject());
            } else {
                live.push(cursor);
            }
        }
        if !inconsistent.is_empty() {
            self.store.mark_resnapshot_required(&inconsistent)?;
            self.trace
                .push(CoordinatorTrace::PoolsMarkedResnapshotRequired {
                    subjects: inconsistent,
                    reason: ResnapshotReason::EventRangeUnavailable,
                });
        }
        Ok(live)
    }

    /// Run one production streaming scan window into its ephemeral spool and
    /// fold it inside one writer-fenced transaction. Returns `Ok(None)` when
    /// the adapter does not implement the spooled path (legacy contract fakes).
    #[expect(
        clippy::too_many_arguments,
        reason = "one serialized spooled window names its explicit range, live cohort, frontier and verification coordinate"
    )]
    #[expect(clippy::too_many_lines)]
    fn run_spooled_window(
        &mut self,
        after_block: u64,
        through: BlockCoordinate,
        target: BlockCoordinate,
        verify: BlockCoordinate,
        head: BlockCoordinate,
        complete_on_success: bool,
        live_cursors: &BTreeMap<PoolSubject, StoredCursor>,
        live_for_refusal: &[PoolSubject],
        stored_frontier: Option<ScanFrontier>,
        frontier_stale: bool,
        baseline_anchored: bool,
    ) -> Result<Option<CatchUpPass>, CoordinatorError> {
        let mut spool = ScanSpool::acquire_with_budget(self.exchange_id, self.spool_memory_budget);
        let previous_boundary = stored_frontier
            .filter(|_| !frontier_stale)
            .map(|frontier| frontier.coordinate());
        let scanned_from =
            match self
                .adapter
                .scan_window(after_block, through, previous_boundary, &mut spool)
            {
                Ok(Some(scanned_from)) => scanned_from,
                Ok(None) => return Ok(None),
                Err(AdapterError::EventRangeUnavailable) => {
                    if !live_for_refusal.is_empty() {
                        self.store.mark_resnapshot_required(live_for_refusal)?;
                        self.trace
                            .push(CoordinatorTrace::PoolsMarkedResnapshotRequired {
                                subjects: live_for_refusal.to_vec(),
                                reason: ResnapshotReason::EventRangeUnavailable,
                            });
                    }
                    self.trace
                        .push(CoordinatorTrace::DiscoveryRangeUnavailable { head });
                    return Ok(Some(CatchUpPass {
                        head,
                        complete: true,
                    }));
                }
                Err(error) => return Err(error.into()),
            };
        if !self.verify_catch_up_coordinate(verify)? {
            return Ok(Some(CatchUpPass {
                head,
                complete: complete_on_success,
            }));
        }
        // Cross-window reorg continuity: before committing window N>1 (or any
        // window after a committed boundary), re-verify the previous boundary
        // is still canonical and chain-linked to this window's first chunk.
        if let Some(previous) = previous_boundary {
            match self.adapter.canonical_hash_at(previous.block_number()) {
                Ok(hash) if hash == previous.block_hash() => {}
                Ok(_) => {
                    return Ok(Some(CatchUpPass {
                        head,
                        complete: false,
                    }));
                }
                Err(error) => return Err(error.into()),
            }
            if let Some(first) = spool.continuity().first() {
                if first.from_block == previous.block_number().saturating_add(1)
                    && first.first_parent_hash != previous.block_hash()
                {
                    return Ok(Some(CatchUpPass {
                        head,
                        complete: false,
                    }));
                }
            }
        }
        let frontier = Self::scan_frontier_advance(
            stored_frontier,
            frontier_stale,
            through,
            Some(scanned_from),
            baseline_anchored,
        );
        let chain_id = self
            .store
            .sync_chain_id()
            .map_err(CoordinatorError::Store)?;
        let exchange_id = self.exchange_id;
        let adapter = &mut self.adapter;
        let store = &mut self.store;
        let discarded_through = &mut self.discarded_through;
        let mut work = |tx: &PoolSyncTransaction<'_>| {
            Self::fold_spooled_window(
                exchange_id,
                adapter,
                tx,
                &mut spool,
                live_cursors,
                through,
                target,
                &frontier,
                chain_id,
                discarded_through,
            )
        };
        let outcome = match store.fold_atomically(&mut work) {
            Ok(outcome) => {
                adapter.fold_committed();
                outcome
            }
            Err(error) => {
                adapter.fold_aborted();
                return Err(error);
            }
        };
        self.trace.extend(outcome.traces);
        self.commit_verified_scan_from(Some(scanned_from));
        self.last_frontier_canonical = true;
        if let Some(progress) = &self.progress {
            progress.catch_up_commit(
                through.block_number(),
                head.block_number(),
                complete_on_success,
            );
        }
        let _ = (
            outcome.discoveries,
            outcome.advancing,
            outcome.late,
            outcome.applied,
        );
        Ok(Some(CatchUpPass {
            head,
            complete: complete_on_success,
        }))
    }

    /// The one-transaction spool fold: classify compact spooled records per
    /// touched pool, apply that pool's event run through the adapter on the
    /// transaction connection, write its receipts/cursor, and drop the run
    /// before the next pool (ADR-119 W7/W8).
    #[expect(
        clippy::too_many_arguments,
        reason = "the atomic fold names every durable effect it lands together"
    )]
    #[expect(clippy::if_same_then_else, clippy::too_many_lines)]
    fn fold_spooled_window(
        _exchange_id: i64,
        adapter: &mut A,
        tx: &PoolSyncTransaction<'_>,
        spool: &mut ScanSpool<A::EventPayload>,
        live_cursors: &BTreeMap<PoolSubject, StoredCursor>,
        through: BlockCoordinate,
        target: BlockCoordinate,
        frontier: &ScanFrontierAdvance,
        chain_id: i64,
        discarded_through: &mut BTreeMap<PoolSubject, u64>,
    ) -> Result<FoldOutcome, AdapterError> {
        let mut traces: Vec<CoordinatorTrace> = Vec::new();
        let mut discoveries: Vec<PoolSubject> = Vec::new();
        let mut late_subjects: Vec<PoolSubject> = Vec::new();
        let mut late_set: BTreeSet<PoolSubject> = BTreeSet::new();
        let mut sequenced: BTreeSet<(PoolSubject, u64, u64)> = BTreeSet::new();
        let mut applied = 0usize;
        let max_coordinate = BlockCoordinate::new(i64::MAX.cast_unsigned(), B256::ZERO);

        for key in spool.subjects_ordered() {
            let records = spool
                .take_subject_records(&key)
                .map_err(AdapterError::Other)?;
            if records.is_empty() {
                continue;
            }
            let mut resolved: Option<PoolSubject> = key.known_subject();
            let first_discovery = records
                .iter()
                .find(|record| record.is_discovery)
                .map(|record| &record.payload);
            if resolved.is_none() {
                let Some(payload) = first_discovery else {
                    return Err(AdapterError::Other(format!(
                        "a spooled candidate {key:?} carries no creation payload"
                    )));
                };
                resolved = Some(adapter.fold_discovery(&key, payload, tx)?);
            }
            let subject = resolved.ok_or_else(|| {
                AdapterError::Other(format!("spooled subject {key:?} did not resolve"))
            })?;
            let live_cursor = live_cursors.get(&subject).cloned();
            let registered = tx
                .cursor(subject)
                .map_err(|error| AdapterError::Other(format!("cursor read failed: {error}")))?
                .is_some();
            let receipt_positions: BTreeSet<(u64, u64)> = tx
                .receipts(subject, max_coordinate)
                .map_err(|error| AdapterError::Other(format!("receipt read failed: {error}")))?
                .into_iter()
                .map(|position| (position.block_number(), position.log_index()))
                .collect();
            let mut to_apply: Vec<PoolSyncEvent<A::EventPayload>> = Vec::new();
            let mut receipt_list: Vec<EventPosition> = Vec::new();
            let mut needs_register = false;
            for record in records {
                let position = EventPosition::new(record.block_number, record.log_index);
                let pair = (record.block_number, record.log_index);
                let Some(cursor) = live_cursor.as_ref() else {
                    let creates =
                        record.is_discovery && !registered && !discoveries.contains(&subject);
                    if creates {
                        if sequenced.insert((subject, pair.0, pair.1)) {
                            to_apply.push(PoolSyncEvent::new(
                                subject,
                                record.block_number,
                                record.log_index,
                                record.payload,
                            ));
                            receipt_list.push(position);
                            applied += 1;
                            needs_register = true;
                            traces.push(CoordinatorTrace::EventApplied {
                                subject,
                                block_number: record.block_number,
                                log_index: record.log_index,
                            });
                        } else {
                            traces.push(CoordinatorTrace::EventDuplicateSkipped {
                                subject,
                                block_number: record.block_number,
                                log_index: record.log_index,
                            });
                        }
                    } else {
                        let guard = discarded_through.entry(subject).or_insert(0);
                        *guard = (*guard).max(record.block_number);
                        traces.push(CoordinatorTrace::EventDiscardedForPending {
                            subject,
                            block_number: record.block_number,
                            log_index: record.log_index,
                        });
                    }
                    continue;
                };
                if late_set.contains(&subject) {
                    continue;
                }
                let snapshot_block = cursor.snapshot().map_or(0, BlockCoordinate::block_number);
                let synced_block = cursor
                    .synced_through()
                    .map_or(0, BlockCoordinate::block_number);
                if record.block_number <= snapshot_block {
                    traces.push(CoordinatorTrace::EventAlreadyReflected {
                        subject,
                        block_number: record.block_number,
                        log_index: record.log_index,
                    });
                    continue;
                }
                let received = receipt_positions.contains(&pair);
                if record.block_number <= synced_block {
                    if received {
                        traces.push(CoordinatorTrace::EventDuplicateSkipped {
                            subject,
                            block_number: record.block_number,
                            log_index: record.log_index,
                        });
                    } else if record.block_number < receipt_retention_floor(synced_block) {
                        traces.push(CoordinatorTrace::EventUnverifiableSkipped {
                            subject,
                            block_number: record.block_number,
                            log_index: record.log_index,
                        });
                    } else {
                        late_set.insert(subject);
                        late_subjects.push(subject);
                        traces.push(CoordinatorTrace::EventLateArrivalResnapshotRequired {
                            subject,
                            block_number: record.block_number,
                            log_index: record.log_index,
                        });
                    }
                } else if received {
                    traces.push(CoordinatorTrace::EventDuplicateSkipped {
                        subject,
                        block_number: record.block_number,
                        log_index: record.log_index,
                    });
                } else if !sequenced.insert((subject, pair.0, pair.1)) {
                    traces.push(CoordinatorTrace::EventDuplicateSkipped {
                        subject,
                        block_number: record.block_number,
                        log_index: record.log_index,
                    });
                } else {
                    to_apply.push(PoolSyncEvent::new(
                        subject,
                        record.block_number,
                        record.log_index,
                        record.payload,
                    ));
                    receipt_list.push(position);
                    applied += 1;
                    traces.push(CoordinatorTrace::EventApplied {
                        subject,
                        block_number: record.block_number,
                        log_index: record.log_index,
                    });
                }
            }
            if !to_apply.is_empty() {
                let floor_block = live_cursor
                    .as_ref()
                    .and_then(StoredCursor::synced_through)
                    .map(BlockCoordinate::block_number);
                adapter.fold_subject_events(subject, &to_apply, floor_block, tx)?;
            }
            if needs_register {
                tx.register(&[subject])
                    .map_err(|error| AdapterError::Other(format!("register failed: {error}")))?;
                discoveries.push(subject);
                traces.push(CoordinatorTrace::PoolDiscovered { subject });
            }
            if !receipt_list.is_empty() {
                tx.record_receipts(subject, &receipt_list)
                    .map_err(|error| {
                        AdapterError::Other(format!("recording receipts failed: {error}"))
                    })?;
            }
        }
        if !late_subjects.is_empty() {
            tx.mark_resnapshot_required(&late_subjects)
                .map_err(|error| {
                    AdapterError::Other(format!("marking late subjects failed: {error}"))
                })?;
            traces.push(CoordinatorTrace::PoolsMarkedResnapshotRequired {
                subjects: late_subjects.clone(),
                reason: ResnapshotReason::LateEventArrival,
            });
        }
        let advancing: Vec<PoolSubject> = live_cursors
            .iter()
            .filter(|(subject, cursor)| {
                !late_set.contains(subject)
                    && cursor.synced_through().is_some_and(|coordinate| {
                        coordinate.block_number() <= through.block_number()
                    })
            })
            .map(|(subject, _)| *subject)
            .collect();
        if !advancing.is_empty() {
            tx.advance_coverage(&advancing, through, target)
                .map_err(|error| {
                    AdapterError::Other(format!("coverage advance failed: {error}"))
                })?;
        }
        tx.advance_scan_frontier(chain_id, frontier)
            .map_err(|error| {
                AdapterError::Other(format!("scan frontier update failed: {error}"))
            })?;
        if applied > 0 || !discoveries.is_empty() || !advancing.is_empty() {
            traces.push(CoordinatorTrace::CoverageAdvanced {
                through,
                subjects: advancing.clone(),
            });
        }
        Ok(FoldOutcome {
            traces,
            discoveries,
            advancing,
            late: late_subjects,
            applied,
        })
    }

    /// ADR-119 D5 step 2: one shared scan to a fresh head, bounded to one
    /// catch-up chunk of live coverage. Returns the selected fresh head and
    /// whether this pass reached it (a bounded chunk leaves `complete` false
    /// so `step` skips snapshotting until the live cohort catches up).
    #[expect(
        clippy::too_many_lines,
        reason = "one serialized catch-up pass names both empty-registry and live scan verification and atomic commit"
    )]
    fn catch_up_to_fresh_head(&mut self) -> Result<CatchUpPass, CoordinatorError> {
        let head = self.adapter.canonical_head()?;
        self.last_head = Some(head);
        self.trace
            .push(CoordinatorTrace::CatchUpHeadSelected { head });
        self.verified_baseline_anchor = None;
        self.baseline_scan_floor = None;
        self.last_frontier_canonical = false;
        let adoption = self.store.legacy_adoption()?;
        if adoption.baseline_invalidated() {
            let block = adoption.baseline.map_or(0, |baseline| baseline.block());
            return Err(CoordinatorError::LegacyBaselineInvalidated {
                exchange_id: self.exchange_id,
                block,
            });
        }
        if adoption.blocks_as_adoption_required() {
            return Err(CoordinatorError::LegacyAdoptionRequired {
                exchange_id: self.exchange_id,
            });
        }
        if let Some(baseline) = adoption.baseline.as_ref() {
            let expected_chain = self.store.sync_chain_id()?.cast_unsigned();
            match self.adapter.endpoint_chain_id() {
                Ok(Some(actual)) if actual != expected_chain => {
                    return Err(CoordinatorError::LegacyBaselineUnverified {
                        exchange_id: self.exchange_id,
                        block: baseline.block(),
                        outcome: "wrong_chain",
                        reason: format!(
                            "RPC endpoint serves chain {actual}, exchange expects chain {expected_chain}"
                        ),
                    });
                }
                Ok(_) => {}
                Err(AdapterError::WrongChain) => {
                    return Err(CoordinatorError::LegacyBaselineUnverified {
                        exchange_id: self.exchange_id,
                        block: baseline.block(),
                        outcome: "wrong_chain",
                        reason: String::from(
                            "RPC endpoint chain id differs from the exchange chain",
                        ),
                    });
                }
                Err(error) => {
                    return Err(CoordinatorError::LegacyBaselineUnverified {
                        exchange_id: self.exchange_id,
                        block: baseline.block(),
                        outcome: "unavailable",
                        reason: error.to_string(),
                    });
                }
            }
            let canonical = match self.adapter.canonical_hash_at(baseline.block()) {
                Ok(hash) => hash,
                Err(AdapterError::WrongChain) => {
                    return Err(CoordinatorError::LegacyBaselineUnverified {
                        exchange_id: self.exchange_id,
                        block: baseline.block(),
                        outcome: "wrong_chain",
                        reason: String::from(
                            "RPC endpoint chain id differs from the exchange chain",
                        ),
                    });
                }
                Err(error) => {
                    return Err(CoordinatorError::LegacyBaselineUnverified {
                        exchange_id: self.exchange_id,
                        block: baseline.block(),
                        outcome: "unavailable",
                        reason: error.to_string(),
                    });
                }
            };
            if canonical != baseline.hash() {
                self.store.invalidate_legacy_baseline()?;
                return Err(CoordinatorError::LegacyBaselineInvalidated {
                    exchange_id: self.exchange_id,
                    block: baseline.block(),
                });
            }
            let lookback = self.adapter.discovery_lookback_blocks();
            if baseline.block() <= lookback {
                return Err(CoordinatorError::AnchorWithinLookback {
                    baseline_block: baseline.block(),
                    lookback,
                });
            }
            self.verified_baseline_anchor = Some(VerifiedBaselineAnchor {
                block: baseline.block(),
                hash: baseline.hash(),
                source: baseline.source(),
                lookback,
            });
        }
        let baseline_floor = self
            .verified_baseline_anchor
            .map(|anchor| anchor.block.saturating_sub(anchor.lookback));
        let stored_frontier = self.store.scan_frontier()?;
        let frontier_stale = match stored_frontier {
            None => false,
            Some(frontier) => {
                let coordinate = frontier.coordinate();
                if coordinate.block_number() > head.block_number() {
                    true
                } else if coordinate == head {
                    false
                } else {
                    self.adapter.canonical_hash_at(coordinate.block_number())?
                        != coordinate.block_hash()
                }
            }
        };
        // A scan-range frontier never proves earlier discovery history by
        // itself: only the separate durable ADR-120 completeness claim allows
        // anchoring above genesis. Without it (Windowed frontier, or a Genesis
        // frontier whose claim write crashed) scan from genesis to establish or
        // repair the claim.
        let durable_discovery_covered = self.store.discovery_covered_from_genesis()?;
        // A verified legacy baseline is a durable discovery anchor too: its
        // floor replaces genesis, and a scanner may resume from the stored
        // frontier above that floor instead of rescanning the prefix on every
        // bounded catch-up chunk.
        let discovery_anchored = durable_discovery_covered || baseline_floor.is_some();
        let frontier_anchor = stored_frontier
            .filter(|_| !frontier_stale && discovery_anchored)
            .filter(|frontier| frontier.coordinate().block_number() <= head.block_number())
            .map(|frontier| frontier.coordinate());
        let cursors: Vec<StoredCursor> = self
            .store
            .live_cursors()?
            .into_iter()
            .filter(|cursor| {
                matches!(
                    cursor.state(),
                    PoolSyncState::CatchingUp | PoolSyncState::Ready
                )
            })
            .collect();
        let live = self.live_cursors_after_reorg_scan(cursors, head)?;
        let live = if let Some(anchor) = self.verified_baseline_anchor {
            let (excluded, admissible): (Vec<StoredCursor>, Vec<StoredCursor>) = live
                .into_iter()
                .partition(|cursor| baseline_excludes_cursor(cursor, anchor));
            let excluded_subjects: Vec<PoolSubject> =
                excluded.iter().map(StoredCursor::subject).collect();
            if !excluded_subjects.is_empty() {
                self.store.mark_resnapshot_required(&excluded_subjects)?;
                self.trace
                    .push(CoordinatorTrace::PoolsMarkedResnapshotRequired {
                        subjects: excluded_subjects,
                        reason: ResnapshotReason::BaselineFloorExcluded,
                    });
            }
            admissible
        } else {
            live
        };
        if live.is_empty() {
            // An empty live set is NOT "nothing to do". A fresh
            // exchange has no snapshotted pool, and the creation events that
            // REGISTER its first pools are only delivered by this shared scan,
            // so it is scanned against an empty snapshotted map — the path that
            // registers discoveries through the one atomic door.
            //
            // A fresh exchange's discovery IS its history scan. Starting at
            // `head - DISCOVERY_LOOKBACK_BLOCKS` could never establish that the
            // creation history was covered, which is exactly what ADR-120's
            // two-sided predicate asks (P1 safety, P2 liveness): at any head at or
            // above the lookback the run refused to complete, forever.
            //
            // The scanned head is verified AFTER the scan returns and BEFORE
            // anything commits: a reorg between head selection and the scan must
            // not let discovery rows, coverage, or a durable claim land from a
            // now-noncanonical head.
            //
            // A durable canonical frontier anchors a restart/steady-state empty
            // scan above genesis instead of rescanning the whole history on every
            // fresh coordinator or pending-only step.
            let lookback = self.adapter.discovery_lookback_blocks();
            let mut after_block = frontier_anchor.map_or(0, |coordinate| {
                coordinate.block_number().saturating_sub(lookback)
            });
            if let Some(floor) = baseline_floor {
                after_block = after_block.max(floor);
                self.baseline_scan_floor = Some(after_block);
            }
            let baseline_anchored = self.verified_baseline_anchor.is_some();
            let empty_live: BTreeMap<PoolSubject, StoredCursor> = BTreeMap::new();
            if let Some(progress) = &self.progress {
                let scanned_from = if after_block == 0 {
                    0
                } else {
                    after_block.saturating_add(1)
                };
                progress.catch_up_start(scanned_from, head.block_number(), head.block_number());
            }
            if let Some(pass) = self.run_spooled_window(
                after_block,
                head,
                head,
                head,
                head,
                true,
                &empty_live,
                &[],
                stored_frontier,
                frontier_stale,
                baseline_anchored,
            )? {
                return Ok(pass);
            }
            let receipt = match self.adapter.scan_events(after_block, head) {
                Ok(receipt) => receipt,
                // A range the node no longer serves cannot discover anything.
                Err(AdapterError::EventRangeUnavailable) => {
                    self.trace
                        .push(CoordinatorTrace::DiscoveryRangeUnavailable { head });
                    return Ok(CatchUpPass {
                        head,
                        complete: true,
                    });
                }
                Err(error) => return Err(error.into()),
            };
            // Verify the SCANNED head before any discovery event commits: a
            // reorg between head selection and the scan must not commit evidence
            // from a now-noncanonical head.
            if !self.verify_catch_up_head(head)? {
                return Ok(CatchUpPass {
                    head,
                    complete: true,
                });
            }
            let (events, scanned_from) = receipt.into_parts();
            let frontier = Self::scan_frontier_advance(
                stored_frontier,
                frontier_stale,
                head,
                scanned_from,
                baseline_anchored,
            );
            let empty: BTreeMap<PoolSubject, StoredCursor> = BTreeMap::new();
            self.apply_scan(&empty, events, head, head, &frontier)?;
            self.commit_verified_scan_from(scanned_from);
            self.last_frontier_canonical = true;
            if let Some(progress) = &self.progress {
                progress.catch_up_commit(head.block_number(), head.block_number(), true);
            }
            return Ok(CatchUpPass {
                head,
                complete: true,
            });
        }
        let coverage_floor = live
            .iter()
            .filter_map(StoredCursor::synced_through)
            .map(BlockCoordinate::block_number)
            .min()
            .unwrap_or(head.block_number());
        let mut default_after = if discovery_anchored {
            coverage_floor.saturating_sub(self.adapter.discovery_lookback_blocks())
        } else {
            0
        };
        if let Some(floor) = baseline_floor {
            default_after = default_after.max(floor);
        }
        // Enumeration-backed families (lookback 0) may anchor a caught-up
        // cohort at the durable frontier instead of over their coverage; a
        // family with a discovery lookback (V4) must keep rescanning that
        // lookback window because a creation log can arrive below coverage.
        let mut after_block = match frontier_anchor {
            Some(frontier)
                if self.adapter.discovery_lookback_blocks() == 0
                    && coverage_floor >= frontier.block_number() =>
            {
                coverage_floor.max(frontier.block_number())
            }
            _ => default_after,
        };
        if let Some(floor) = baseline_floor {
            after_block = after_block.max(floor);
            self.baseline_scan_floor = Some(after_block);
        }
        let baseline_anchored = self.verified_baseline_anchor.is_some();
        let chunk_end = coverage_floor.saturating_add(self.scan_chunk_blocks);
        let catch_up_complete = chunk_end >= head.block_number();
        let through = if catch_up_complete {
            head
        } else {
            let through_block = chunk_end;
            let through_hash = match self.adapter.canonical_hash_at(through_block) {
                Ok(hash) => hash,
                Err(error) => {
                    self.trace.push(CoordinatorTrace::CatchUpHeadUnverified {
                        head: BlockCoordinate::new(through_block, B256::ZERO),
                    });
                    return Err(error.into());
                }
            };
            BlockCoordinate::new(through_block, through_hash)
        };
        let by_subject: BTreeMap<PoolSubject, StoredCursor> = live
            .iter()
            .cloned()
            .map(|cursor| (cursor.subject(), cursor))
            .collect();
        let live_subjects: Vec<PoolSubject> = live.iter().map(StoredCursor::subject).collect();
        if let Some(progress) = &self.progress {
            let scanned_from = if after_block == 0 {
                0
            } else {
                after_block.saturating_add(1)
            };
            progress.catch_up_start(scanned_from, through.block_number(), head.block_number());
        }
        if let Some(pass) = self.run_spooled_window(
            after_block,
            through,
            head,
            through,
            head,
            catch_up_complete,
            &by_subject,
            &live_subjects,
            stored_frontier,
            frontier_stale,
            baseline_anchored,
        )? {
            return Ok(pass);
        }
        let receipt = match self.adapter.scan_events(after_block, through) {
            Ok(receipt) => receipt,
            Err(AdapterError::EventRangeUnavailable) => {
                let subjects: Vec<PoolSubject> = live.iter().map(StoredCursor::subject).collect();
                self.store.mark_resnapshot_required(&subjects)?;
                self.trace
                    .push(CoordinatorTrace::PoolsMarkedResnapshotRequired {
                        subjects,
                        reason: ResnapshotReason::EventRangeUnavailable,
                    });
                // A refused live scan is still a refused discovery range: the
                // completion guard must see the refusal even though the pools
                // above resnapshot.
                self.trace
                    .push(CoordinatorTrace::DiscoveryRangeUnavailable { head });
                return Ok(CatchUpPass {
                    head,
                    complete: true,
                });
            }
            Err(error) => return Err(error.into()),
        };
        // D7: the head must still be canonical BEFORE anything commits on
        // its evidence. Failing to verify the NEW head is an uncommitted
        // chunk abort: no family row, receipt, coverage or cursor state is
        // invalidated (acceptance example 15, B4-S1). The head's own
        // freshness says nothing about any pool's stored coordinates — a
        // transient read failure or a head-only mismatch must not fleet
        // every pool into a fresh snapshot and destroy its duplicate
        // window. The NEXT pass's stored-coordinate scan marks exactly the
        // pools whose own snapshot or synced-through hash is actually
        // noncanonical.
        if !self.verify_catch_up_coordinate(through)? {
            return Ok(CatchUpPass {
                head,
                complete: catch_up_complete,
            });
        }
        let (events, scanned_from) = receipt.into_parts();
        let frontier = Self::scan_frontier_advance(
            stored_frontier,
            frontier_stale,
            through,
            scanned_from,
            baseline_anchored,
        );
        self.apply_scan(&by_subject, events, through, head, &frontier)?;
        self.commit_verified_scan_from(scanned_from);
        self.last_frontier_canonical = true;
        if let Some(progress) = &self.progress {
            progress.catch_up_commit(
                through.block_number(),
                head.block_number(),
                catch_up_complete,
            );
        }
        Ok(CatchUpPass {
            head,
            complete: catch_up_complete,
        })
    }

    /// The frontier update one verified scan proves: monotonic advance when
    /// the stored frontier is canonical and not ahead of `through`, explicit
    /// rewind when a reorg, above-head stored frontier, or noncanonical hash
    /// invalidated it. `Genesis` is offered only when the receipt's ACTUAL
    /// scanned lower bound is block 0.
    fn scan_frontier_advance(
        stored_frontier: Option<ScanFrontier>,
        frontier_stale: bool,
        through: BlockCoordinate,
        scanned_from: Option<u64>,
        baseline_anchored: bool,
    ) -> ScanFrontierAdvance {
        let origin = if scanned_from == Some(0) && !baseline_anchored {
            ScanFrontierOrigin::Genesis
        } else {
            ScanFrontierOrigin::Windowed
        };
        let rewinds = frontier_stale
            || stored_frontier.is_some_and(|frontier| {
                let current = frontier.coordinate();
                through.block_number() < current.block_number()
                    || (through.block_number() == current.block_number()
                        && through.block_hash() != current.block_hash())
            });
        if rewinds {
            ScanFrontierAdvance::rewind(through, origin)
        } else {
            ScanFrontierAdvance::advance(through, origin)
        }
    }

    /// Verify `head`'s hash is canonical before its scan evidence may commit.
    /// Returns `false` after tracing `CatchUpHeadUnverified` on mismatch; a
    /// hash-read failure returns the adapter error after tracing it.
    fn verify_catch_up_head(&mut self, head: BlockCoordinate) -> Result<bool, CoordinatorError> {
        self.verify_catch_up_coordinate(head)
    }

    /// Verify one coordinate (the fresh head or a bounded catch-up through)
    /// against the canonical hash before its evidence may commit.
    fn verify_catch_up_coordinate(
        &mut self,
        coordinate: BlockCoordinate,
    ) -> Result<bool, CoordinatorError> {
        let canonical = match self.adapter.canonical_hash_at(coordinate.block_number()) {
            Ok(canonical) => canonical,
            Err(error) => {
                self.trace
                    .push(CoordinatorTrace::CatchUpHeadUnverified { head: coordinate });
                return Err(error.into());
            }
        };
        if canonical != coordinate.block_hash() {
            self.trace
                .push(CoordinatorTrace::CatchUpHeadUnverified { head: coordinate });
            return Ok(false);
        }
        Ok(true)
    }

    /// Mark pools `ResnapshotRequired` and trace why, in one place so
    /// every refusal path states the same evidence.
    fn mark_resnapshot_quietly(
        &mut self,
        subjects: &[PoolSubject],
        reason: ResnapshotReason,
    ) -> Result<(), CoordinatorError> {
        if subjects.is_empty() {
            return Ok(());
        }
        self.store.mark_resnapshot_required(subjects)?;
        self.trace
            .push(CoordinatorTrace::PoolsMarkedResnapshotRequired {
                subjects: subjects.to_vec(),
                reason,
            });
        Ok(())
    }

    /// Sequence one shared scan in canonical order (D4/D5), returning
    /// the snapshotted subjects whose coverage may advance to the head.
    #[expect(clippy::too_many_lines)]
    fn apply_scan(
        &mut self,
        snapshotted: &BTreeMap<PoolSubject, StoredCursor>,
        mut events: Vec<PoolSyncEvent<A::EventPayload>>,
        through: BlockCoordinate,
        target: BlockCoordinate,
        frontier: &ScanFrontierAdvance,
    ) -> Result<(), CoordinatorError> {
        events.sort_by(|left, right| {
            (left.block_number(), left.log_index()).cmp(&(right.block_number(), right.log_index()))
        });
        let mut late: BTreeSet<PoolSubject> = BTreeSet::new();
        let mut to_apply: Vec<&PoolSyncEvent<A::EventPayload>> = Vec::new();
        let mut receipts: BTreeMap<PoolSubject, Vec<EventPosition>> = BTreeMap::new();
        // Positions this scan already sequenced for application. One scan
        // can deliver the same position twice; inserting the receipt later
        // would dedupe the row but not the family mutation, so the scan is
        // deduped HERE, before anything is applied (B2-C1).
        let mut sequenced: BTreeSet<(PoolSubject, u64, u64)> = BTreeSet::new();
        for event in &events {
            let subject = event.subject();
            let position = EventPosition::new(event.block_number(), event.log_index());
            // B4-C3: an `Initialize`-style discovery is the only event
            // allowed to reach a pool with no cursor row. Its apply writes
            // the family row the registration door demands, and the row,
            // the `Pending` cursor and the receipt are ONE commit (D2).
            let creates = self.creates_unregistered(event)?;
            let Some(cursor) = snapshotted.get(&subject) else {
                if creates {
                    self.sequence_discovery(
                        event,
                        position,
                        &mut sequenced,
                        &mut to_apply,
                        &mut receipts,
                    );
                    continue;
                }
                // Pending pool (D6): discard. The snapshot phase of
                // this same step selects its pin after this discard,
                // at or after the catch-up head, so the event's
                // effect is in the snapshot by construction (D5).
                let entry = self.discarded_through.entry(subject).or_insert(0);
                *entry = (*entry).max(event.block_number());
                self.trace.push(CoordinatorTrace::EventDiscardedForPending {
                    subject,
                    block_number: event.block_number(),
                    log_index: event.log_index(),
                });
                continue;
            };
            if late.contains(&subject) {
                continue;
            }
            let snapshot_block = cursor.snapshot().map_or(0, BlockCoordinate::block_number);
            let synced_block = cursor
                .synced_through()
                .map_or(0, BlockCoordinate::block_number);
            // At or before the snapshot pin the committed snapshot
            // already includes the event (D4): classification there
            // never consults a receipt, so a receipt-store failure
            // cannot abort a chunk whose events are simply skipped.
            if event.block_number() <= snapshot_block {
                self.trace.push(CoordinatorTrace::EventAlreadyReflected {
                    subject,
                    block_number: event.block_number(),
                    log_index: event.log_index(),
                });
                continue;
            }
            // D4 duplicate evidence is durable and BOUNDED: the store
            // classifies the position against the receipts still inside
            // the retention window, and the coordinator branches on that
            // classification alone.
            let verdict = self.store.receipt_verdict(
                subject,
                position,
                cursor
                    .synced_through()
                    .unwrap_or_else(|| BlockCoordinate::new(0, B256::ZERO)),
            )?;
            let received = verdict == ReceiptVerdict::Present;
            if event.block_number() <= synced_block {
                if received {
                    self.trace.push(CoordinatorTrace::EventDuplicateSkipped {
                        subject,
                        block_number: event.block_number(),
                        log_index: event.log_index(),
                    });
                } else if verdict == ReceiptVerdict::Pruned {
                    // Evidence aged out of the bounded window: skip it and
                    // say so, rather than inventing a late arrival.
                    self.trace.push(CoordinatorTrace::EventUnverifiableSkipped {
                        subject,
                        block_number: event.block_number(),
                        log_index: event.log_index(),
                    });
                } else {
                    // Coverage passed this position without applying
                    // the event (D4): never apply it late.
                    late.insert(subject);
                    self.trace
                        .push(CoordinatorTrace::EventLateArrivalResnapshotRequired {
                            subject,
                            block_number: event.block_number(),
                            log_index: event.log_index(),
                        });
                }
            } else if received {
                self.trace.push(CoordinatorTrace::EventDuplicateSkipped {
                    subject,
                    block_number: event.block_number(),
                    log_index: event.log_index(),
                });
            } else if !sequenced.insert((subject, event.block_number(), event.log_index())) {
                // A second copy of a position this scan already
                // sequenced: it is a duplicate, and applying it again
                // would mutate the family rows twice.
                self.trace.push(CoordinatorTrace::EventDuplicateSkipped {
                    subject,
                    block_number: event.block_number(),
                    log_index: event.log_index(),
                });
            } else {
                to_apply.push(event);
                receipts.entry(subject).or_default().push(position);
                self.trace.push(CoordinatorTrace::EventApplied {
                    subject,
                    block_number: event.block_number(),
                    log_index: event.log_index(),
                });
            }
        }
        let discoveries = self.unregistered_discoveries(&to_apply)?;
        // Mixed-height cohorts: only pools at or behind this chunk's `through`
        // advance. A pool already ahead of `through` (for example after a
        // restart/migration or a lower ceiling) is not regressed and joins when
        // a later chunk reaches its coordinate.
        let advancing: Vec<PoolSubject> = snapshotted
            .iter()
            .filter(|(_, cursor)| {
                cursor
                    .synced_through()
                    .is_some_and(|coord| coord.block_number() <= through.block_number())
            })
            .map(|(subject, _)| *subject)
            .collect();
        self.commit_scan(
            &to_apply,
            receipts,
            &late,
            advancing,
            through,
            target,
            &discoveries,
            frontier,
        )
    }

    /// Sequence a discovery event's creation effect once per position: it is
    /// applied with its receipt beside it, and the pool it creates registers
    /// in the commit that writes its family row (B4-C3). A second copy of the
    /// position mutates nothing.
    fn sequence_discovery<'event>(
        &mut self,
        event: &'event PoolSyncEvent<A::EventPayload>,
        position: EventPosition,
        sequenced: &mut BTreeSet<(PoolSubject, u64, u64)>,
        to_apply: &mut Vec<&'event PoolSyncEvent<A::EventPayload>>,
        receipts: &mut BTreeMap<PoolSubject, Vec<EventPosition>>,
    ) {
        let subject = event.subject();
        let key = (subject, event.block_number(), event.log_index());
        if sequenced.insert(key) {
            to_apply.push(event);
            receipts.entry(subject).or_default().push(position);
            self.trace.push(CoordinatorTrace::EventApplied {
                subject,
                block_number: event.block_number(),
                log_index: event.log_index(),
            });
        } else {
            self.trace.push(CoordinatorTrace::EventDuplicateSkipped {
                subject,
                block_number: event.block_number(),
                log_index: event.log_index(),
            });
        }
    }

    /// Whether `event` creates a pool this coordinator has not registered:
    /// the one case where an event may reach a subject with no cursor row,
    /// because its own apply writes the family row (B4-C3).
    fn creates_unregistered(
        &self,
        event: &PoolSyncEvent<A::EventPayload>,
    ) -> Result<bool, CoordinatorError> {
        let Some(discovered) = event.discovers() else {
            return Ok(false);
        };
        Ok(!self.store.contains_subject(discovered)?)
    }

    /// The unregistered pools the just-sequenced events CREATE, in canonical
    /// order. Only an APPLIED event wrote its pool's family row, so only its
    /// discovery registers — inside the transaction that wrote that row
    /// (B4-C3). A discarded or skipped discovery event creates nothing, and
    /// waits for a delivery this coordinator actually applies.
    fn unregistered_discoveries(
        &self,
        applied: &[&PoolSyncEvent<A::EventPayload>],
    ) -> Result<Vec<PoolSubject>, CoordinatorError> {
        let mut discoveries: Vec<PoolSubject> = Vec::new();
        let mut seen: BTreeSet<PoolSubject> = BTreeSet::new();
        for event in applied {
            if let Some(discovered) = event.discovers() {
                if !self.store.contains_subject(discovered)? && seen.insert(discovered) {
                    discoveries.push(discovered);
                }
            }
        }
        Ok(discoveries)
    }

    /// Commit one scan's sequenced work: mark late arrivals for a
    /// resnapshot, then land the family effects, their receipts, the
    /// coverage advance and the verified scan frontier as ONE unit. A chunk
    /// with no family effects still commits its coverage
    /// and frontier atomically, including an empty-registry scan.
    #[expect(
        clippy::too_many_arguments,
        reason = "the atomic scan commit names every durable effect it lands together"
    )]
    fn commit_scan(
        &mut self,
        to_apply: &[&PoolSyncEvent<A::EventPayload>],
        receipts: BTreeMap<PoolSubject, Vec<EventPosition>>,
        late: &BTreeSet<PoolSubject>,
        mut advancing: Vec<PoolSubject>,
        through: BlockCoordinate,
        target: BlockCoordinate,
        discoveries: &[PoolSubject],
        frontier: &ScanFrontierAdvance,
    ) -> Result<(), CoordinatorError> {
        if !late.is_empty() {
            let late_subjects: Vec<PoolSubject> = late.iter().copied().collect();
            self.mark_resnapshot_quietly(&late_subjects, ResnapshotReason::LateEventArrival)?;
            advancing.retain(|subject| !late.contains(subject));
        }
        let applied_events = to_apply;
        let receipt_list: Vec<(PoolSubject, Vec<EventPosition>)> = receipts.into_iter().collect();
        let coverage = CoverageAdvance::new(advancing.clone(), through, target);
        let mut apply = |family: Option<&Connection>| -> Result<(), AdapterError> {
            for event in applied_events {
                self.adapter.apply_event(event, family)?;
            }
            Ok(())
        };
        self.store.apply_events_atomically(
            &mut apply,
            &receipt_list,
            &coverage,
            discoveries,
            Some(frontier),
        )?;
        for subject in discoveries {
            self.trace
                .push(CoordinatorTrace::PoolDiscovered { subject: *subject });
        }
        if !to_apply.is_empty() || !discoveries.is_empty() || !advancing.is_empty() {
            self.trace.push(CoordinatorTrace::CoverageAdvanced {
                through,
                subjects: advancing,
            });
        }
        Ok(())
    }

    /// ADR-119 D5 step 3: snapshot one bounded pending batch at a fresh
    /// pin selected after catch-up. `catch_up_head` bounds the pin from
    /// below together with every pending discard recorded so far.
    #[expect(clippy::too_many_lines)]
    fn snapshot_batch(
        &mut self,
        catch_up_head: BlockCoordinate,
        pending: Vec<PoolSubject>,
    ) -> Result<StepOutcome, CoordinatorError> {
        let pin = self.adapter.canonical_head()?;
        let mut required_block = catch_up_head.block_number();
        for subject in &pending {
            if let Some(discarded) = self.discarded_through.get(subject) {
                required_block = required_block.max(*discarded);
            }
        }
        if pin.block_number() < required_block {
            return Err(CoordinatorError::StalePin {
                pin,
                required_block,
            });
        }
        self.store.begin_snapshot(&pending)?;
        let started = Instant::now();
        if let Some(progress) = &self.progress {
            let (total, ready, pending_count) = self.store.report().map_or((0, 0, 0), |view| {
                (view.total(), view.ready(), view.pending())
            });
            progress.snapshot_start(
                pin.block_number(),
                u64::try_from(pending.len()).unwrap_or(u64::MAX),
                total,
                ready,
                pending_count,
            );
        }
        let reads = match self.adapter.read_snapshot(pin, &pending) {
            Ok(reads) => reads,
            Err(AdapterError::PrunedState) => {
                return self.abort_batch(pin, &pending, AbortReason::PrunedState, started);
            }
            Err(error) => {
                self.abort_batch_quietly(
                    pin,
                    &pending,
                    AbortReason::PersistFailed(error.to_string()),
                    started,
                )?;
                return Err(error.into());
            }
        };
        for read in &reads {
            if read.pin_used() != pin {
                let actual = read.pin_used();
                self.abort_batch_quietly(
                    pin,
                    &pending,
                    AbortReason::PinMismatch { actual },
                    started,
                )?;
                return Err(CoordinatorError::PinMismatch {
                    expected: pin,
                    actual,
                });
            }
        }
        let read_subjects: BTreeSet<PoolSubject> =
            reads.iter().map(SnapshotRead::subject).collect();
        let pending_set: BTreeSet<PoolSubject> = pending.iter().copied().collect();
        if read_subjects != pending_set || reads.len() != pending.len() {
            self.abort_batch_quietly(
                pin,
                &pending,
                AbortReason::SnapshotSubjectsMismatch,
                started,
            )?;
            return Err(CoordinatorError::SnapshotSubjectsMismatch);
        }
        let canonical = match self.adapter.canonical_hash_at(pin.block_number()) {
            Ok(canonical) => canonical,
            Err(error) => {
                // A failed read is no verdict on the pin, but a batch left
                // `Snapshotting` is invisible to `pending_batch`, so an
                // ordinary `step` would never retry these subjects: abort
                // the batch exactly like every other post-begin failure
                // (B5-C3).
                self.abort_batch_quietly(
                    pin,
                    &pending,
                    AbortReason::PersistFailed(error.to_string()),
                    started,
                )?;
                return Err(error.into());
            }
        };
        if canonical != pin.block_hash() {
            self.abort_batch_quietly(
                pin,
                &pending,
                AbortReason::PinReorg { actual: canonical },
                started,
            )?;
            return Err(CoordinatorError::PinReorg {
                pin,
                actual: canonical,
            });
        }
        // The family rows and the cursor coordinates the batch is
        // certified by are ONE commit (D2): a failure in either leaves
        // neither behind, so a committed pool never disagrees with its
        // cursor.
        let mut persist = |family: Option<&Connection>| -> Result<(), AdapterError> {
            self.adapter.persist_snapshot(pin, &reads, family)
        };
        if let Err(error) = self
            .store
            .commit_snapshot_atomically(pin, &pending, &mut persist)
        {
            let adapter_error = match error {
                CoordinatorError::Adapter(error) => error,
                other => {
                    self.abort_batch_quietly(
                        pin,
                        &pending,
                        AbortReason::PersistFailed(other.to_string()),
                        started,
                    )?;
                    return Err(other);
                }
            };
            if matches!(adapter_error, AdapterError::PrunedState) {
                return self.abort_batch(pin, &pending, AbortReason::PrunedState, started);
            }
            let reason = AbortReason::PersistFailed(adapter_error.to_string());
            self.abort_batch_quietly(pin, &pending, reason, started)?;
            return Err(adapter_error.into());
        }
        self.trace.push(CoordinatorTrace::SnapshotCommitted {
            pin,
            subjects: pending.clone(),
        });
        if let Some(progress) = &self.progress {
            progress.snapshot_commit(
                pin.block_number(),
                u64::try_from(pending.len()).unwrap_or(u64::MAX),
                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            );
        }
        // B4-C2: the committed snapshot is state at the pin, so it already
        // includes every event each discarded position named. The guards
        // those discards raised have done their work and must not outlive
        // the state they bounded — otherwise a valid lower canonical pin
        // stays refused as `StalePin` for the rest of the process. A
        // discard recorded by a LATER pass still bounds the next pin.
        for subject in &pending {
            self.discarded_through.remove(subject);
        }
        Ok(StepOutcome::Snapshotted {
            pin,
            subjects: pending,
        })
    }

    /// Return an aborted batch to pending (via `ResnapshotRequired`,
    /// the store's edge back from `Snapshotting`) and report the abort
    /// as a retryable outcome.
    fn abort_batch(
        &mut self,
        pin: BlockCoordinate,
        pending: &[PoolSubject],
        reason: AbortReason,
        started: Instant,
    ) -> Result<StepOutcome, CoordinatorError> {
        self.abort_batch_quietly(pin, pending, reason.clone(), started)?;
        Ok(StepOutcome::SnapshotAborted { pin, reason })
    }

    #[expect(clippy::needless_pass_by_value)]
    fn abort_batch_quietly(
        &mut self,
        pin: BlockCoordinate,
        pending: &[PoolSubject],
        reason: AbortReason,
        started: Instant,
    ) -> Result<(), CoordinatorError> {
        self.store.mark_resnapshot_required(pending)?;
        self.trace.push(CoordinatorTrace::SnapshotBatchAborted {
            pin,
            subjects: pending.to_vec(),
            reason: reason.clone(),
        });
        self.trace
            .push(CoordinatorTrace::PoolsMarkedResnapshotRequired {
                subjects: pending.to_vec(),
                reason: ResnapshotReason::BatchAborted(reason.clone()),
            });
        if let Some(progress) = &self.progress {
            progress.snapshot_abort(
                pin.block_number(),
                u64::try_from(pending.len()).unwrap_or(u64::MAX),
                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                &format!("{reason:?}"),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod fence_order_tests {
    use super::*;
    use alloy::primitives::{Address, B256};
    use degenbot_db::fixture::FixtureDb;
    use degenbot_db::sync::{Mode, ProjectionId, RunStart};
    use rusqlite::{params, Connection};
    use tempfile::TempDir;

    fn seed(path: &std::path::Path) -> (i64, ProjectionId, PoolSubject) {
        let (db, _state) = FixtureDb::open_for_writes(path).unwrap();
        let exchange = db
            .upsert_exchange(1, "uniswap_v2", Address::repeat_byte(0xf3), None)
            .unwrap();
        let conn = db.lock();
        conn.execute_batch(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, 1, '0x0000000000000000000000000000000000000001', 'T0', 'T0', 18), \
                    (2, 1, '0x0000000000000000000000000000000000000002', 'T1', 'T1', 18);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (1, ?1, 1, 'uniswap_v2', 1, 2, ?2)",
            params![Address::repeat_byte(0xb1).to_checksum(None), exchange.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) \
             VALUES (1, 3, 3, 1000)",
            [],
        )
        .unwrap();
        (
            exchange.id,
            ProjectionId::pool_exchange(path, 1, exchange.id).unwrap(),
            PoolSubject::Pool { id: 1 },
        )
    }

    fn state(conn: &Connection) -> (String, Option<i64>, Option<i64>) {
        conn.query_row(
            "SELECT state, snapshot_block, synced_through_block FROM pool_sync_cursors \
             WHERE subject_kind = 'pool' AND subject_id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    }

    fn run_case(
        prepare: impl FnOnce(&PoolUpdaterDb<'_>, i64, &PoolSubject),
        mutate: impl FnOnce(&mut DbPoolSyncStore<'_>, &PoolSubject) -> Result<u64, PoolSyncError>,
        check: impl FnOnce(&Connection),
    ) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("fence-order.db");
        let (exchange_id, projection, subject) = seed(&path);
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        prepare(&updater, exchange_id, &subject);
        let fence = PoolCoordinatorRun::acquire(
            &updater,
            std::slice::from_ref(&projection),
            &RunStart {
                mode: Mode::Continuous,
                target_spec: Some(String::from("one_shot:test")),
                family: Some(String::from("pool")),
                pending_action_resolved: false,
                now_ms: 1,
            },
        )
        .unwrap();
        let lock_path = fence.lock_paths()[0].clone();
        let mut store =
            DbPoolSyncStore::new_fenced(&updater, exchange_id, Rc::new(RefCell::new(fence)));
        arm_fence_fault_hook(move || {
            let _ = std::fs::remove_file(lock_path);
        });
        let result = mutate(&mut store, &subject);
        clear_fence_fault_hook();
        assert!(
            matches!(
                result,
                Err(PoolSyncError::Fence(ref error))
                    if matches!(error.as_ref(), SyncError::FenceCompromised { .. })
            ),
            "expected a pre-commit FenceCompromised refusal, got {result:?}"
        );
        let conn = Connection::open(&path).unwrap();
        check(&conn);
    }

    #[test]
    fn register_reconciles_before_commit() {
        run_case(
            |_, _, _| {},
            |store, subject| store.register(std::slice::from_ref(subject)),
            |conn| {
                let count: i64 = conn
                    .query_row("SELECT COUNT(*) FROM pool_sync_cursors", [], |row| {
                        row.get(0)
                    })
                    .unwrap();
                assert_eq!(count, 0, "a compromised register commits no row");
            },
        );
    }

    #[test]
    fn begin_snapshot_reconciles_before_commit() {
        run_case(
            |updater, exchange_id, subject| {
                updater
                    .register_pool_sync_subjects(exchange_id, std::slice::from_ref(subject))
                    .unwrap();
            },
            |store, subject| store.begin_snapshot(std::slice::from_ref(subject)),
            |conn| {
                assert_eq!(
                    state(conn),
                    (String::from("pending"), None, None),
                    "a compromised begin_snapshot leaves Pending"
                );
            },
        );
    }

    #[test]
    fn commit_snapshot_reconciles_before_commit() {
        run_case(
            |updater, exchange_id, subject| {
                updater
                    .register_pool_sync_subjects(exchange_id, std::slice::from_ref(subject))
                    .unwrap();
                updater
                    .begin_pool_snapshot_batch(exchange_id, std::slice::from_ref(subject))
                    .unwrap();
            },
            |store, subject| {
                store.commit_snapshot(
                    BlockCoordinate::new(10, B256::ZERO),
                    std::slice::from_ref(subject),
                )
            },
            |conn| {
                assert_eq!(
                    state(conn),
                    (String::from("snapshotting"), None, None),
                    "a compromised commit_snapshot leaves the batch in Snapshotting"
                );
            },
        );
    }

    #[test]
    fn advance_coverage_reconciles_before_commit() {
        run_case(
            |updater, exchange_id, subject| {
                updater
                    .register_pool_sync_subjects(exchange_id, std::slice::from_ref(subject))
                    .unwrap();
                updater
                    .begin_pool_snapshot_batch(exchange_id, std::slice::from_ref(subject))
                    .unwrap();
                updater
                    .commit_pool_snapshot_batch(
                        exchange_id,
                        BlockCoordinate::new(10, B256::ZERO),
                        std::slice::from_ref(subject),
                    )
                    .unwrap();
            },
            |store, subject| {
                store.advance_coverage(
                    std::slice::from_ref(subject),
                    BlockCoordinate::new(20, B256::repeat_byte(0x20)),
                    BlockCoordinate::new(20, B256::repeat_byte(0x20)),
                )
            },
            |conn| {
                assert_eq!(
                    state(conn),
                    (String::from("catching_up"), Some(10), Some(10)),
                    "a compromised advance_coverage leaves the cursor at 10"
                );
            },
        );
    }

    #[test]
    fn mark_resnapshot_required_reconciles_before_commit() {
        run_case(
            |updater, exchange_id, subject| {
                updater
                    .register_pool_sync_subjects(exchange_id, std::slice::from_ref(subject))
                    .unwrap();
                updater
                    .begin_pool_snapshot_batch(exchange_id, std::slice::from_ref(subject))
                    .unwrap();
                updater
                    .commit_pool_snapshot_batch(
                        exchange_id,
                        BlockCoordinate::new(10, B256::ZERO),
                        std::slice::from_ref(subject),
                    )
                    .unwrap();
            },
            |store, subject| store.mark_resnapshot_required(std::slice::from_ref(subject)),
            |conn| {
                assert_eq!(
                    state(conn),
                    (String::from("catching_up"), Some(10), Some(10)),
                    "a compromised mark_resnapshot_required leaves the cursor unmarked"
                );
            },
        );
    }
}
