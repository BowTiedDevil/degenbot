//! The moving-pin coordinator's sequencing contract (ADR-119 acceptance
//! examples 1-9), driven through the coordinator interface with fake
//! adapters and a fake cursor store that mirrors the db doors'
//! transition rules. The fake adapter records the pin of every snapshot
//! subcall: there is no `latest` spelling anywhere in the interface, so
//! every recorded read pin is an explicit coordinate the coordinator
//! selected (D2/D10).

#![expect(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::assert_is_empty,
    clippy::result_large_err,
    clippy::panic
)]

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::Rc;

use alloy::primitives::B256;
use degenbot_db::discovery_coverage::{
    CanonicalVerification, LegacyAdoptionState, LegacyBaseline, LegacyBaselineSource,
};
use degenbot_db::sync::pool_sync::{ScanFrontier, ScanFrontierAdvance, ScanFrontierOrigin};
use degenbot_db::sync::{
    BlockCoordinate, EventPosition, PoolSubject, PoolSyncError, PoolSyncState, ReceiptVerdict,
    RECEIPT_RETENTION_BLOCKS,
};
use degenbot_pool_updater::{
    drive_assembled, AbortReason, AdapterError, CoordinatorError, CoordinatorTrace,
    CoverageAdvance, FamilyWrite, PoolSyncAdapter, PoolSyncCoordinator, PoolSyncEvent,
    PoolSyncStore, ResnapshotReason, RunContext, RunStop, ScanReceipt, SnapshotRead, StepOutcome,
    StoredCursor, SyncReportView,
};

const EXCHANGE: i64 = 7;

fn hash_for(block: u64) -> B256 {
    let mut bytes = [0u8; 32];
    bytes[24..].copy_from_slice(&block.to_be_bytes());
    B256::from(bytes)
}

fn coord(block: u64) -> BlockCoordinate {
    BlockCoordinate::new(block, hash_for(block))
}

fn pool(id: i64) -> PoolSubject {
    PoolSubject::Pool { id }
}

fn label(subject: PoolSubject) -> String {
    match subject {
        PoolSubject::Pool { id } => format!("pool:{id}"),
        PoolSubject::ManagedPool { id } => format!("managed_pool:{id}"),
    }
}

/// The family rows a family writer produces, shared by the store's
/// registration door and the fake adapter's family writes: they are two
/// halves of one transaction, so they must read and write one set. Only a
/// family write adds a row, so a fake adapter that writes none is refused
/// by registration exactly as production `tx.register` refuses a pool with
/// no `pools` / `managed_pools` row (B4-C3 / B5-C2).
#[derive(Debug, Default, Clone)]
struct FamilyRows(Rc<RefCell<BTreeSet<PoolSubject>>>);

impl FamilyRows {
    fn insert(&self, subject: PoolSubject) {
        self.0.borrow_mut().insert(subject);
    }

    fn extend(&self, subjects: impl IntoIterator<Item = PoolSubject>) {
        self.0.borrow_mut().extend(subjects);
    }

    fn contains(&self, subject: &PoolSubject) -> bool {
        self.0.borrow().contains(subject)
    }

    fn snapshot(&self) -> BTreeSet<PoolSubject> {
        self.0.borrow().clone()
    }

    /// Put the set back as it was before a transaction that never committed.
    fn restore(&self, rows: BTreeSet<PoolSubject>) {
        *self.0.borrow_mut() = rows;
    }
}

/// Receipt-door observation shared across the store clone a
/// transaction body runs against: how many verdict queries each
/// subject received, and whether the door must refuse (B6-C1).
#[derive(Debug, Default, Clone)]
struct ReceiptProbe(Rc<RefCell<ReceiptProbeState>>);

#[derive(Debug, Default)]
struct ReceiptProbeState {
    queries: BTreeMap<PoolSubject, usize>,
    fail: bool,
}

impl ReceiptProbe {
    fn queries_for(&self, subject: PoolSubject) -> usize {
        self.0.borrow().queries.get(&subject).copied().unwrap_or(0)
    }
}

/// In-memory cursor store mirroring the db lane's v17 door semantics:
/// legal edges only, whole-batch validation before any row moves, the
/// registration door's row requirement, and the receipt invalidation and
/// pruning the shipped doors perform on commit, resnapshot marking and
/// coverage advance (B4-C4).
#[derive(Debug, Default, Clone)]
struct FakeStore {
    cursors: BTreeMap<PoolSubject, StoredCursor>,
    receipts: BTreeSet<(PoolSubject, u64, u64)>,
    frontier: Option<ScanFrontier>,
    genesis_claimed: bool,
    receipt_probe: ReceiptProbe,
    /// The family rows the fake adapter's writer doors have produced: a
    /// subject is registrable only once its own `pools` /
    /// `managed_pools` row exists, exactly as the db's registration door
    /// requires (B4-C3). The store only READS this set; every row in it
    /// comes from an adapter family write (B5-C2).
    rows: FamilyRows,
    legacy: LegacyAdoptionState,
    invalidate_calls: usize,
}

impl FakeStore {
    fn seeded(cursors: Vec<StoredCursor>) -> Self {
        // A stored cursor can only exist for a pool whose family row
        // exists, so seeding one seeds the row too.
        let rows = FamilyRows::default();
        rows.extend(cursors.iter().map(StoredCursor::subject));
        Self {
            rows,
            cursors: cursors.into_iter().map(|c| (c.subject(), c)).collect(),
            receipts: BTreeSet::new(),
            frontier: None,
            genesis_claimed: false,
            receipt_probe: ReceiptProbe::default(),
            legacy: LegacyAdoptionState::none(),
            invalidate_calls: 0,
        }
    }

    fn with_verified_baseline(mut self, block: u64, hash: B256) -> Self {
        self.legacy = LegacyAdoptionState {
            baseline: Some(LegacyBaseline::new(
                block,
                hash,
                LegacyBaselineSource::V25Staging,
                CanonicalVerification::Verified,
                false,
            )),
            adoption_required: false,
            staged_evidence: false,
            resolved_by_resnapshot: false,
        };
        self
    }

    /// The family rows the fake's writer doors actually created, ordered.
    fn rows(&self) -> BTreeSet<PoolSubject> {
        self.rows.snapshot()
    }

    fn cursor(&self, subject: PoolSubject) -> StoredCursor {
        self.cursors.get(&subject).expect("cursor seeded").clone()
    }

    fn receipt_queries(&self, subject: PoolSubject) -> usize {
        self.receipt_probe.queries_for(subject)
    }

    /// One transaction body: the family write first, then the cursor
    /// commit. The scratch clone shares the family-row handle, so the row
    /// the family write creates is exactly what `register` validates.
    fn commit_snapshot_in(
        store: &mut Self,
        pin: BlockCoordinate,
        subjects: &[PoolSubject],
        persist: &mut FamilyWrite<'_>,
    ) -> Result<u64, CoordinatorError> {
        persist(None)?;
        Ok(store.commit_snapshot(pin, subjects)?)
    }

    /// One transaction body for a scan's effects: apply, register the
    /// discoveries whose own family rows the apply just created, record the
    /// receipts, and advance coverage — all or nothing (B2-S1).
    fn apply_events_in(
        store: &mut Self,
        apply: &mut FamilyWrite<'_>,
        receipts: &[(PoolSubject, Vec<EventPosition>)],
        coverage: &CoverageAdvance,
        discoveries: &[PoolSubject],
        frontier: Option<&ScanFrontierAdvance>,
    ) -> Result<u64, CoordinatorError> {
        apply(None)?;
        // No door here writes a family row: only the adapter's apply did, so
        // registering a discovery the adapter wrote no row for is refused
        // exactly as production `tx.register` refuses it (B4-C3 / B5-C2).
        store.register(discoveries)?;
        let mut recorded = 0;
        for (subject, positions) in receipts {
            for position in positions {
                if store
                    .receipts
                    .insert((*subject, position.block_number(), position.log_index()))
                {
                    recorded += 1;
                }
            }
        }
        if !coverage.is_empty() {
            store.advance_coverage(coverage.subjects(), coverage.through(), coverage.target())?;
        }
        if let Some(advance) = frontier {
            store.advance_scan_frontier(advance)?;
        }
        Ok(recorded)
    }

    /// The db lane's frontier door semantics mirrored in memory: monotonic
    /// advance with a sticky genesis origin, or the explicit rewind door.
    fn advance_scan_frontier(
        &mut self,
        advance: &ScanFrontierAdvance,
    ) -> Result<ScanFrontier, PoolSyncError> {
        let origin = |existing: Option<ScanFrontierOrigin>| {
            if existing == Some(ScanFrontierOrigin::Genesis)
                || advance.origin() == ScanFrontierOrigin::Genesis
            {
                ScanFrontierOrigin::Genesis
            } else {
                ScanFrontierOrigin::Windowed
            }
        };
        if advance.rewinds() {
            let current = self.frontier.ok_or(PoolSyncError::ScanFrontierMissing {
                exchange_id: EXCHANGE,
            })?;
            let next = ScanFrontier::new(advance.coordinate(), origin(Some(current.origin())));
            self.frontier = Some(next);
            return Ok(next);
        }
        if let Some(current) = self.frontier {
            let current_coordinate = current.coordinate();
            if advance.coordinate().block_number() == current_coordinate.block_number() {
                if advance.coordinate().block_hash() != current_coordinate.block_hash() {
                    return Err(PoolSyncError::ScanFrontierConflict {
                        exchange_id: EXCHANGE,
                        block: advance.coordinate().block_number(),
                        current: current_coordinate,
                        attempted: advance.coordinate(),
                    });
                }
                let next = ScanFrontier::new(advance.coordinate(), origin(Some(current.origin())));
                self.frontier = Some(next);
                return Ok(next);
            }
            if advance.coordinate().block_number() < current_coordinate.block_number() {
                return Err(PoolSyncError::ScanFrontierRegression {
                    exchange_id: EXCHANGE,
                    current: current_coordinate,
                    attempted: advance.coordinate(),
                });
            }
            let next = ScanFrontier::new(advance.coordinate(), origin(Some(current.origin())));
            self.frontier = Some(next);
            return Ok(next);
        }
        let next = ScanFrontier::new(advance.coordinate(), origin(None));
        self.frontier = Some(next);
        Ok(next)
    }

    /// The receipt positions stored for one pool, ordered.
    fn receipt_positions(&self, subject: PoolSubject) -> Vec<(u64, u64)> {
        self.receipts
            .iter()
            .filter(|(held, ..)| *held == subject)
            .map(|(_, block, log_index)| (*block, *log_index))
            .collect()
    }
}

impl PoolSyncStore for FakeStore {
    fn register(&mut self, subjects: &[PoolSubject]) -> Result<u64, PoolSyncError> {
        for subject in subjects {
            if !self.cursors.contains_key(subject) && !self.rows.contains(subject) {
                // Only a family row the adapter itself wrote can admit a
                // pool the store has never seen (B5-C2).
                return Err(PoolSyncError::UnknownSubject {
                    subject: label(*subject),
                });
            }
        }
        let mut inserted = 0;
        for subject in subjects {
            if !self.cursors.contains_key(subject) {
                self.cursors.insert(
                    *subject,
                    StoredCursor::new(*subject, PoolSyncState::Pending, None, None),
                );
                inserted += 1;
            }
        }
        Ok(inserted)
    }

    fn cursors_among(&self, subjects: &[PoolSubject]) -> Result<Vec<StoredCursor>, PoolSyncError> {
        Ok(subjects
            .iter()
            .filter_map(|subject| self.cursors.get(subject).cloned())
            .collect())
    }

    fn pending_batch(&self, limit: usize) -> Result<Vec<PoolSubject>, PoolSyncError> {
        if limit == 0 {
            return Err(PoolSyncError::ZeroLimit);
        }
        Ok(self
            .cursors
            .values()
            .filter(|cursor| {
                matches!(
                    cursor.state(),
                    PoolSyncState::Pending | PoolSyncState::ResnapshotRequired
                )
            })
            .take(limit)
            .map(StoredCursor::subject)
            .collect())
    }

    fn begin_snapshot(&mut self, subjects: &[PoolSubject]) -> Result<u64, PoolSyncError> {
        if subjects.is_empty() {
            return Err(PoolSyncError::EmptyBatch);
        }
        for subject in subjects {
            let cursor = self
                .cursors
                .get(subject)
                .ok_or_else(|| PoolSyncError::CursorMissing {
                    subject: label(*subject),
                })?;
            if !matches!(
                cursor.state(),
                PoolSyncState::Pending | PoolSyncState::ResnapshotRequired
            ) {
                return Err(PoolSyncError::IllegalTransition {
                    subject: label(*subject),
                    from: cursor.state(),
                    to: "snapshotting",
                });
            }
        }
        for subject in subjects {
            let cursor = self.cursors.get_mut(subject).expect("validated");
            *cursor = StoredCursor::new(
                *subject,
                PoolSyncState::Snapshotting,
                cursor.snapshot(),
                cursor.synced_through(),
            );
        }
        Ok(u64::try_from(subjects.len()).unwrap_or(0))
    }

    fn commit_snapshot(
        &mut self,
        pin: BlockCoordinate,
        subjects: &[PoolSubject],
    ) -> Result<u64, PoolSyncError> {
        if subjects.is_empty() {
            return Err(PoolSyncError::EmptyBatch);
        }
        let mut pending: Vec<PoolSubject> = Vec::new();
        for subject in subjects {
            let cursor = self
                .cursors
                .get(subject)
                .ok_or_else(|| PoolSyncError::CursorMissing {
                    subject: label(*subject),
                })?;
            match cursor.state() {
                PoolSyncState::Snapshotting => pending.push(*subject),
                PoolSyncState::CatchingUp | PoolSyncState::Ready
                    if cursor.snapshot() == Some(pin) && cursor.synced_through() == Some(pin) => {}
                other => {
                    return Err(PoolSyncError::IllegalTransition {
                        subject: label(*subject),
                        from: other,
                        to: "catching_up",
                    });
                }
            }
        }
        for subject in &pending {
            self.cursors.insert(
                *subject,
                StoredCursor::new(*subject, PoolSyncState::CatchingUp, Some(pin), Some(pin)),
            );
            // A committed snapshot is state at the pin, so every receipt the
            // subject holds is stale: the shipped door deletes them all, at
            // every height (ADR-119 D7, B2-C2).
            self.receipts.retain(|(held, ..)| held != subject);
        }
        Ok(u64::try_from(pending.len()).unwrap_or(0))
    }

    fn advance_coverage(
        &mut self,
        subjects: &[PoolSubject],
        through: BlockCoordinate,
        target: BlockCoordinate,
    ) -> Result<u64, PoolSyncError> {
        if subjects.is_empty() {
            return Err(PoolSyncError::EmptyBatch);
        }
        let mut moving: Vec<(PoolSubject, PoolSyncState)> = Vec::new();
        for subject in subjects {
            let cursor = self
                .cursors
                .get(subject)
                .ok_or_else(|| PoolSyncError::CursorMissing {
                    subject: label(*subject),
                })?;
            if !matches!(
                cursor.state(),
                PoolSyncState::CatchingUp | PoolSyncState::Ready
            ) {
                return Err(PoolSyncError::IllegalTransition {
                    subject: label(*subject),
                    from: cursor.state(),
                    to: "advance_coverage",
                });
            }
            let current =
                cursor
                    .synced_through()
                    .ok_or_else(|| PoolSyncError::InconsistentCursor {
                        subject: label(*subject),
                        detail: "no synced_through".to_string(),
                    })?;
            if through == current {
                // Same coordinate: the coordinate write is redundant but the
                // readiness judgment is not (the db lane's B1-C1 door
                // behavior). Without this the fake models the retired
                // skip-only door, and an idle head could never reach Ready.
                let to = if through.reaches(target) {
                    PoolSyncState::Ready
                } else {
                    PoolSyncState::CatchingUp
                };
                if cursor.state() != to {
                    moving.push((*subject, to));
                }
                continue;
            }
            if through.block_number() == current.block_number() {
                return Err(PoolSyncError::CoverageConflict {
                    subject: label(*subject),
                    block: through.block_number(),
                    current,
                    attempted: through,
                });
            }
            if through < current {
                return Err(PoolSyncError::CoverageRegression {
                    subject: label(*subject),
                    current,
                    attempted: through,
                });
            }
            let to = if through.reaches(target) {
                PoolSyncState::Ready
            } else {
                PoolSyncState::CatchingUp
            };
            moving.push((*subject, to));
        }
        for (subject, state) in &moving {
            let cursor = self.cursors.get(subject).expect("validated").clone();
            if cursor.synced_through() != Some(through) {
                // Bounded retention: evidence older than the horizon can no
                // longer prove anything, so the coverage advance prunes it
                // (ADR-119 D4, B2-C3), exactly as the shipped door does.
                let floor = through
                    .block_number()
                    .saturating_sub(RECEIPT_RETENTION_BLOCKS);
                self.receipts
                    .retain(|(held, block, _)| held != subject || *block >= floor);
            }
            self.cursors.insert(
                *subject,
                StoredCursor::new(*subject, *state, cursor.snapshot(), Some(through)),
            );
        }
        Ok(u64::try_from(moving.len()).unwrap_or(0))
    }

    fn mark_resnapshot_required(&mut self, subjects: &[PoolSubject]) -> Result<u64, PoolSyncError> {
        if subjects.is_empty() {
            return Err(PoolSyncError::EmptyBatch);
        }
        for subject in subjects {
            let cursor = self
                .cursors
                .get(subject)
                .ok_or_else(|| PoolSyncError::CursorMissing {
                    subject: label(*subject),
                })?;
            if cursor.state() == PoolSyncState::Pending {
                return Err(PoolSyncError::IllegalTransition {
                    subject: label(*subject),
                    from: cursor.state(),
                    to: "resnapshot_required",
                });
            }
        }
        let mut marked = 0;
        for subject in subjects {
            // Invalidation is complete at marking time: the shipped door
            // deletes every receipt for the subject, even if it is never
            // re-snapshotted (B2-C2).
            self.receipts.retain(|(held, ..)| held != subject);
            let cursor = self.cursors.get_mut(subject).expect("validated");
            if cursor.state() != PoolSyncState::ResnapshotRequired {
                *cursor = StoredCursor::new(
                    *subject,
                    PoolSyncState::ResnapshotRequired,
                    cursor.snapshot(),
                    cursor.synced_through(),
                );
                marked += 1;
            }
        }
        Ok(marked)
    }

    fn subjects(&self) -> Result<Vec<PoolSubject>, PoolSyncError> {
        Ok(self.cursors.keys().copied().collect())
    }

    fn scan_frontier(&self) -> Result<Option<ScanFrontier>, PoolSyncError> {
        Ok(self.frontier)
    }

    fn legacy_adoption(&self) -> Result<LegacyAdoptionState, PoolSyncError> {
        Ok(self.legacy.clone())
    }

    fn invalidate_legacy_baseline(&mut self) -> Result<(), PoolSyncError> {
        self.invalidate_calls += 1;
        if let Some(baseline) = self.legacy.baseline.clone() {
            self.legacy.baseline = Some(LegacyBaseline::new(
                baseline.block(),
                baseline.hash(),
                baseline.source(),
                CanonicalVerification::Mismatch,
                true,
            ));
        }
        Ok(())
    }

    fn discovery_covered_from_genesis(&self) -> Result<bool, PoolSyncError> {
        Ok(self.genesis_claimed)
    }

    fn receipt_verdict(
        &self,
        subject: PoolSubject,
        position: EventPosition,
        synced_through: BlockCoordinate,
    ) -> Result<ReceiptVerdict, PoolSyncError> {
        {
            let mut probe = self.receipt_probe.0.borrow_mut();
            *probe.queries.entry(subject).or_default() += 1;
            if probe.fail {
                return Err(PoolSyncError::CursorMissing {
                    subject: label(subject),
                });
            }
        }
        // The db door's classification, mirrored: a stored receipt wins,
        // then the bounded retention window decides Absent vs Pruned.
        if self
            .receipts
            .contains(&(subject, position.block_number(), position.log_index()))
        {
            return Ok(ReceiptVerdict::Present);
        }
        let floor = synced_through
            .block_number()
            .saturating_sub(RECEIPT_RETENTION_BLOCKS);
        if position.block_number() >= floor {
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
        // Rollback semantics of a real transaction: run against a clone and
        // swap it in only when every write succeeds. The family rows the
        // persist creates are part of the same unit, so they go back with
        // the cursor rows when it refuses (B5-C2).
        let rows_before = self.rows.snapshot();
        let mut scratch = self.clone();
        match Self::commit_snapshot_in(&mut scratch, pin, subjects, persist) {
            Ok(committed) => {
                *self = scratch;
                Ok(committed)
            }
            Err(error) => {
                self.rows.restore(rows_before);
                Err(error)
            }
        }
    }

    fn apply_events_atomically(
        &mut self,
        apply: &mut FamilyWrite<'_>,
        receipts: &[(PoolSubject, Vec<EventPosition>)],
        coverage: &CoverageAdvance,
        discoveries: &[PoolSubject],
        frontier: Option<&ScanFrontierAdvance>,
    ) -> Result<u64, CoordinatorError> {
        let rows_before = self.rows.snapshot();
        let mut scratch = self.clone();
        match Self::apply_events_in(
            &mut scratch,
            apply,
            receipts,
            coverage,
            discoveries,
            frontier,
        ) {
            Ok(recorded) => {
                *self = scratch;
                Ok(recorded)
            }
            Err(error) => {
                self.rows.restore(rows_before);
                Err(error)
            }
        }
    }

    fn report(&self) -> Result<SyncReportView, PoolSyncError> {
        let (mut discovered, mut snapshotting, mut catching_up, mut ready, mut resnapshot) =
            (0u64, 0u64, 0u64, 0u64, 0u64);
        let mut min_synced: Option<BlockCoordinate> = None;
        let mut uncovered = false;
        for cursor in self.cursors.values() {
            match cursor.state() {
                PoolSyncState::Pending => discovered += 1,
                PoolSyncState::Snapshotting => snapshotting += 1,
                PoolSyncState::CatchingUp => catching_up += 1,
                PoolSyncState::Ready => ready += 1,
                PoolSyncState::ResnapshotRequired => resnapshot += 1,
            }
            match cursor.synced_through() {
                Some(synced) => {
                    min_synced = Some(
                        min_synced.map_or(synced, |current: BlockCoordinate| current.min(synced)),
                    );
                }
                None => uncovered = true,
            }
        }
        let total = discovered + snapshotting + catching_up + ready + resnapshot;
        if uncovered {
            min_synced = None;
        }
        Ok(SyncReportView::new(
            EXCHANGE,
            total,
            discovered,
            0,
            snapshotting,
            catching_up,
            ready,
            resnapshot,
            min_synced,
        ))
    }
}

/// The one-shot failures the fake injects into a single adapter call, so a
/// test can drive a transient node or family error.
#[derive(Debug, Default)]
struct Faults {
    /// Refuse the next family persist.
    persist: bool,
    /// Refuse the next family apply.
    apply: bool,
    /// Refuse one hash read at this block, modelling a transient node error
    /// during pin verification.
    hash_read_at: Option<u64>,
    /// Refuse the next shared event scan, modelling a transport/cap error.
    scan_error: Option<AdapterError>,
    /// Return the alternate hash on the second canonical lookup at this block,
    /// modelling a reorg between bounded-through derivation and verification.
    hash_switch_after: Option<(u64, B256)>,
}

/// A scripted chain: queued canonical heads, hash overrides for reorgs,
/// a prune-once pin, and an event script the shared scan over-delivers
/// (the coordinator filters per pool by cursor).
#[derive(Debug)]
struct FakeAdapter {
    heads: VecDeque<BlockCoordinate>,
    last_head: BlockCoordinate,
    hash_overrides: BTreeMap<u64, B256>,
    events: Vec<PoolSyncEvent<u64>>,
    prune_once_at_block: Option<u64>,
    faults: Faults,
    /// Whether the family writes create the pool's own row. An adapter that
    /// creates none is refused by registration, as production refuses it.
    create_rows: bool,
    /// The family rows the family writes create, shared with the store's
    /// registration door (B5-C2).
    rows: FamilyRows,
    /// Refuse a hash read for a block above the last drawn head, as a
    /// pruned/reorged node does: on a rewound branch the old coordinates
    /// name blocks that no longer exist.
    strict_heads: bool,
    hash_queries: Vec<u64>,
    scan_afters: Vec<u64>,
    lookback_blocks: u64,
    filter_events_after_block: bool,
    scan_throughs: Vec<BlockCoordinate>,
    read_pins: Vec<BlockCoordinate>,
    applied: Vec<(PoolSubject, u64, u64, u64)>,
    persisted: Vec<(PoolSubject, BlockCoordinate, u64)>,
    canonical_unavailable_at: Option<u64>,
    wrong_chain_at: Option<u64>,
    endpoint_chain_id: Option<u64>,
}

impl FakeAdapter {
    fn new(heads: &[u64]) -> Self {
        Self {
            heads: heads.iter().map(|block| coord(*block)).collect(),
            last_head: coord(0),
            hash_overrides: BTreeMap::new(),
            events: Vec::new(),
            prune_once_at_block: None,
            faults: Faults::default(),
            create_rows: true,
            rows: FamilyRows::default(),
            strict_heads: false,
            hash_queries: Vec::new(),
            scan_afters: Vec::new(),
            lookback_blocks: 0,
            filter_events_after_block: false,
            scan_throughs: Vec::new(),
            read_pins: Vec::new(),
            applied: Vec::new(),
            persisted: Vec::new(),
            canonical_unavailable_at: None,
            wrong_chain_at: None,
            endpoint_chain_id: None,
        }
    }

    fn event(subject: PoolSubject, block: u64, log_index: u64, amount: u64) -> PoolSyncEvent<u64> {
        PoolSyncEvent::new(subject, block, log_index, amount)
    }
}

impl PoolSyncAdapter for FakeAdapter {
    type EventPayload = u64;
    type SnapshotPayload = u64;

    fn scanned_from(&self) -> Option<u64> {
        None
    }

    fn discovery_lookback_blocks(&self) -> u64 {
        self.lookback_blocks
    }

    fn canonical_head(&mut self) -> Result<BlockCoordinate, AdapterError> {
        if let Some(head) = self.heads.pop_front() {
            self.last_head = head;
        }
        Ok(self.last_head)
    }

    fn endpoint_chain_id(&mut self) -> Result<Option<u64>, AdapterError> {
        Ok(self.endpoint_chain_id)
    }

    fn canonical_hash_at(&mut self, block_number: u64) -> Result<B256, AdapterError> {
        self.hash_queries.push(block_number);
        if self.canonical_unavailable_at == Some(block_number) {
            return Err(AdapterError::CanonicalUnavailable);
        }
        if self.wrong_chain_at == Some(block_number) {
            return Err(AdapterError::WrongChain);
        }
        if self.faults.hash_read_at == Some(block_number) {
            self.faults.hash_read_at = None;
            return Err(AdapterError::Other(format!(
                "transient hash read failure at block {block_number}"
            )));
        }
        if let Some((switch_block, alternate)) = self.faults.hash_switch_after {
            let calls = self
                .hash_queries
                .iter()
                .filter(|block| **block == switch_block)
                .count();
            if block_number == switch_block && calls >= 2 {
                return Ok(alternate);
            }
        }
        if self.strict_heads && block_number > self.last_head.block_number() {
            return Err(AdapterError::Other(format!(
                "no canonical hash for block {block_number} above the head {}",
                self.last_head.block_number()
            )));
        }
        Ok(self
            .hash_overrides
            .get(&block_number)
            .copied()
            .unwrap_or_else(|| hash_for(block_number)))
    }

    fn scan_events(
        &mut self,
        after_block: u64,
        through: BlockCoordinate,
    ) -> Result<ScanReceipt<u64>, AdapterError> {
        if let Some(error) = self.faults.scan_error.take() {
            return Err(error);
        }
        self.scan_afters.push(after_block);
        self.scan_throughs.push(through);
        let from_block = if after_block == 0 {
            0
        } else {
            after_block.saturating_add(1)
        };
        Ok(ScanReceipt::new(
            self.events
                .iter()
                .filter(|event| event.block_number() <= through.block_number())
                .filter(|event| {
                    !self.filter_events_after_block || event.block_number() >= from_block
                })
                .cloned()
                .collect(),
            Some(after_block),
        ))
    }

    fn read_snapshot(
        &mut self,
        pin: BlockCoordinate,
        subjects: &[PoolSubject],
    ) -> Result<Vec<SnapshotRead<u64>>, AdapterError> {
        if self.prune_once_at_block == Some(pin.block_number()) {
            self.prune_once_at_block = None;
            return Err(AdapterError::PrunedState);
        }
        let mut reads = Vec::with_capacity(subjects.len());
        for subject in subjects {
            self.read_pins.push(pin);
            reads.push(SnapshotRead::new(*subject, pin, pin.block_number()));
        }
        Ok(reads)
    }

    fn persist_snapshot(
        &mut self,
        pin: BlockCoordinate,
        reads: &[SnapshotRead<u64>],
        _family: Option<&rusqlite::Connection>,
    ) -> Result<(), AdapterError> {
        if self.faults.persist {
            self.faults.persist = false;
            return Err(AdapterError::Other("family write refused".to_string()));
        }
        for read in reads {
            // The persist writes the pool's family state, so the pool is
            // row-backed only after this write ran (B5-C2).
            if self.create_rows {
                self.rows.insert(read.subject());
            }
            self.persisted.push((read.subject(), pin, *read.payload()));
        }
        Ok(())
    }

    fn apply_event(
        &mut self,
        event: &PoolSyncEvent<u64>,
        _family: Option<&rusqlite::Connection>,
    ) -> Result<(), AdapterError> {
        if self.faults.apply {
            self.faults.apply = false;
            return Err(AdapterError::Other("family apply refused".to_string()));
        }
        if let Some(discovered) = event.discovers() {
            // One family write: the effect AND the creation row the
            // registration door demands, or neither (B4-C3).
            if self.create_rows {
                self.rows.insert(discovered);
            }
        }
        self.applied.push((
            event.subject(),
            event.block_number(),
            event.log_index(),
            *event.payload(),
        ));
        Ok(())
    }
}

fn coordinator(
    adapter: FakeAdapter,
    store: FakeStore,
    batch_limit: usize,
    known: &[PoolSubject],
) -> PoolSyncCoordinator<FakeAdapter, FakeStore> {
    // A caller only names pools the database already holds, so the fake's
    // family rows state what the deployment's `pools` / `managed_pools`
    // rows would. A pool discovered by an event has NO row here — that is
    // the case B4-C3 exercises.
    store.rows.extend(known.iter().copied());
    // One family transaction has one row set: the fake adapter writes the
    // rows the fake store's registration door reads (B5-C2).
    let mut adapter = adapter;
    adapter.rows = store.rows.clone();
    PoolSyncCoordinator::new(adapter, store, EXCHANGE, batch_limit, known).expect("coordinator")
}

fn snapshotted(subject: PoolSubject, at: u64) -> StoredCursor {
    StoredCursor::new(
        subject,
        PoolSyncState::CatchingUp,
        Some(coord(at)),
        Some(coord(at)),
    )
}

fn trace_count(trace: &[CoordinatorTrace], wanted: &CoordinatorTrace) -> usize {
    trace.iter().filter(|entry| *entry == wanted).count()
}

/// ADR-119 example 1 + 3: events at/before the snapshot are already
/// reflected and never applied; a pool no event touches still advances
/// coverage to the target.
#[test]
fn events_before_the_snapshot_never_apply_and_coverage_advances_without_events() {
    let subject = pool(1);
    let mut adapter = FakeAdapter::new(&[120]);
    adapter.events = vec![
        FakeAdapter::event(subject, 99, 5, 1),
        FakeAdapter::event(subject, 100, 7, 2),
    ];
    let store = FakeStore::seeded(vec![snapshotted(subject, 100)]);
    let mut coordinator = coordinator(adapter, store, 16, &[subject]);

    let outcome = coordinator.step().expect("step");

    assert_eq!(outcome, StepOutcome::CaughtUpOnly { head: coord(120) });
    assert_eq!(coordinator.adapter().applied, []);
    let cursor = coordinator.store().cursor(subject);
    assert_eq!(cursor.synced_through(), Some(coord(120)));
    assert_eq!(cursor.snapshot(), Some(coord(100)));
    assert_eq!(cursor.state(), PoolSyncState::Ready);
    assert_eq!(
        trace_count(
            coordinator.trace(),
            &CoordinatorTrace::EventAlreadyReflected {
                subject,
                block_number: 99,
                log_index: 5,
            },
        ),
        1
    );
}

/// ADR-119 D4 / B6-C1: a delivery at or before the snapshot pin is
/// already reflected by construction, so classification never consults
/// a receipt for it — a refusing receipt door cannot abort the chunk,
/// no query is made for the subject, and coverage still advances.
#[test]
fn pre_snapshot_delivery_never_queries_the_receipt_door() {
    let subject = pool(1);
    let mut adapter = FakeAdapter::new(&[120]);
    adapter.events = vec![FakeAdapter::event(subject, 99, 5, 1)];
    let store = FakeStore::seeded(vec![snapshotted(subject, 100)]);
    store.receipt_probe.0.borrow_mut().fail = true;
    let mut coordinator = coordinator(adapter, store, 16, &[subject]);

    let outcome = coordinator.step().expect("step");

    assert_eq!(outcome, StepOutcome::CaughtUpOnly { head: coord(120) });
    assert_eq!(coordinator.adapter().applied, []);
    assert_eq!(coordinator.store().receipt_queries(subject), 0);
    assert_eq!(
        coordinator.store().cursor(subject).synced_through(),
        Some(coord(120))
    );
    assert_eq!(
        trace_count(
            coordinator.trace(),
            &CoordinatorTrace::EventAlreadyReflected {
                subject,
                block_number: 99,
                log_index: 5,
            },
        ),
        1
    );
}

/// ADR-119 example 2: an event after the snapshot applies exactly once;
/// its duplicate delivery after coverage passes it changes nothing.
#[test]
fn event_after_the_snapshot_applies_exactly_once_despite_duplicate_delivery() {
    let subject = pool(1);
    let mut adapter = FakeAdapter::new(&[110, 120]);
    adapter.events = vec![FakeAdapter::event(subject, 101, 3, 42)];
    let store = FakeStore::seeded(vec![snapshotted(subject, 100)]);
    let mut coordinator = coordinator(adapter, store, 16, &[subject]);

    coordinator.step().expect("first step");
    coordinator.step().expect("second step");

    assert_eq!(coordinator.adapter().applied, vec![(subject, 101, 3, 42)]);
    assert_eq!(
        coordinator.store().cursor(subject).synced_through(),
        Some(coord(120))
    );
    assert!(coordinator.trace().iter().any(|entry| matches!(
        entry,
        CoordinatorTrace::EventDuplicateSkipped { subject: s, .. } if *s == subject
    )));
}

/// ADR-119 D4: an event that arrives only after coverage advanced past
/// it (never applied) is not applied late — the pool resnapshots at a
/// fresh pin in the same serialized step.
#[test]
fn late_event_arrival_after_coverage_forces_resnapshot_not_late_apply() {
    let subject = pool(1);
    let adapter = FakeAdapter::new(&[120, 121]);
    let store = FakeStore::seeded(vec![snapshotted(subject, 100)]);
    let mut coordinator = coordinator(adapter, store, 16, &[subject]);

    coordinator.step().expect("first step");
    assert_eq!(
        coordinator.store().cursor(subject).synced_through(),
        Some(coord(120))
    );
    coordinator
        .adapter_mut()
        .events
        .push(FakeAdapter::event(subject, 110, 1, 5));
    let outcome = coordinator.step().expect("second step");

    assert_eq!(coordinator.adapter().applied, []);
    assert_eq!(
        outcome,
        StepOutcome::Snapshotted {
            pin: coord(121),
            subjects: vec![subject],
        }
    );
    assert!(coordinator.trace().iter().any(|entry| matches!(
        entry,
        CoordinatorTrace::PoolsMarkedResnapshotRequired {
            reason: ResnapshotReason::LateEventArrival,
            subjects,
        } if subjects.contains(&subject)
    )));
    assert_eq!(
        coordinator.store().cursor(subject).snapshot(),
        Some(coord(121))
    );
}

/// ADR-119 example 4 + 9: pruning aborts only the in-flight batch;
/// committed batches keep their evidence, the same identities retry at
/// a fresh pin, and derived completeness holds at mixed heights.
#[test]
fn pruning_retries_only_the_inflight_batch_at_a_fresh_head() {
    let (a, b, c, d) = (pool(1), pool(2), pool(3), pool(4));
    let mut adapter = FakeAdapter::new(&[100, 100, 115, 115, 116, 116]);
    adapter.prune_once_at_block = Some(100);
    let store = FakeStore::seeded(vec![snapshotted(d, 100)]);
    let mut coordinator = coordinator(adapter, store, 16, &[a, b, c, d]);

    let first = coordinator.step().expect("first step");
    assert_eq!(
        first,
        StepOutcome::SnapshotAborted {
            pin: coord(100),
            reason: AbortReason::PrunedState,
        }
    );
    assert_eq!(coordinator.adapter().persisted, []);
    for subject in [a, b, c] {
        assert_eq!(
            coordinator.store().cursor(subject).state(),
            PoolSyncState::ResnapshotRequired
        );
        assert_eq!(coordinator.store().cursor(subject).snapshot(), None);
    }
    // The previously committed batch is byte-identical evidence.
    assert_eq!(coordinator.store().cursor(d).snapshot(), Some(coord(100)));

    let second = coordinator.step().expect("second step");
    assert_eq!(
        second,
        StepOutcome::Snapshotted {
            pin: coord(115),
            subjects: vec![a, b, c],
        }
    );
    let persisted_subjects: BTreeSet<PoolSubject> = coordinator
        .adapter()
        .persisted
        .iter()
        .map(|(subject, _, _)| *subject)
        .collect();
    assert_eq!(persisted_subjects, BTreeSet::from([a, b, c]));
    assert!(coordinator
        .adapter()
        .persisted
        .iter()
        .all(|(_, pin, _)| *pin == coord(115)));
    // One more catch-up carries the fresh batch to Ready; mixed
    // snapshot heights (D at 100, the retried batch at 115) still
    // derive one completeness verdict at the common target (D8,
    // example 9).
    coordinator.step().expect("catch-up step");
    let report = coordinator.report().expect("report");
    assert_eq!(coordinator.store().cursor(d).snapshot(), Some(coord(100)));
    assert_eq!(coordinator.store().cursor(a).snapshot(), Some(coord(115)));
    assert!(report.is_complete_for(coord(116)));
}

/// B13-C3: a block-0 lower bound from an unverified scan is discarded and
/// never promoted by a later verified scan from >0.
#[test]
fn an_unverified_scan_bound_is_not_promoted_by_a_later_verified_scan() {
    let subject = pool(1);
    let mut adapter = FakeAdapter::new(&[100, 100]);
    adapter.hash_overrides.insert(100, B256::repeat_byte(0xEE));
    let mut store = FakeStore::seeded(vec![StoredCursor::new(
        subject,
        PoolSyncState::CatchingUp,
        Some(coord(0)),
        Some(coord(0)),
    )]);
    store.genesis_claimed = true;
    let mut coordinator = coordinator(adapter, store, 16, &[subject]);

    coordinator
        .step()
        .expect("an unverified head is a scoped outcome");
    assert_eq!(
        coordinator.verified_scanned_from(),
        None,
        "the unverified block-0 bound is discarded"
    );

    coordinator.store_mut().cursors.insert(
        subject,
        StoredCursor::new(
            subject,
            PoolSyncState::CatchingUp,
            Some(coord(80)),
            Some(coord(80)),
        ),
    );
    coordinator.adapter_mut().hash_overrides.clear();
    coordinator.step().expect("the later head verifies");
    assert_eq!(
        coordinator.verified_scanned_from(),
        Some(80),
        "only the later verified scan's actual bound is promoted"
    );
}

/// ADR-119 example 8: an event discarded for a pending pool predates
/// that pool's snapshot pin in the serialized order, so no transition
/// is lost — the trace order is the proof.
#[test]
fn pending_discard_always_predates_the_snapshot_pin() {
    let (a, b) = (pool(1), pool(2));
    let mut adapter = FakeAdapter::new(&[110, 110]);
    adapter.events = vec![
        FakeAdapter::event(a, 103, 1, 7),
        FakeAdapter::event(b, 105, 1, 9),
    ];
    let store = FakeStore::seeded(vec![snapshotted(a, 100)]);
    let mut coordinator = coordinator(adapter, store, 16, &[a, b]);

    let outcome = coordinator.step().expect("step");

    assert_eq!(
        outcome,
        StepOutcome::Snapshotted {
            pin: coord(110),
            subjects: vec![b],
        }
    );
    assert_eq!(coordinator.adapter().applied, vec![(a, 103, 1, 7)]);
    let discard_at = coordinator
        .trace()
        .iter()
        .position(|entry| {
            matches!(
                entry,
                CoordinatorTrace::EventDiscardedForPending { subject, block_number: 105, .. }
                    if *subject == b
            )
        })
        .expect("discard traced");
    let commit_at = coordinator
        .trace()
        .iter()
        .position(|entry| {
            matches!(
                entry,
                CoordinatorTrace::SnapshotCommitted { pin, subjects }
                    if *pin == coord(110) && subjects.contains(&b)
            )
        })
        .expect("commit traced");
    assert!(discard_at < commit_at, "discard precedes pin selection");
    // The snapshot payload was read at the pin that postdates the event.
    assert_eq!(coordinator.adapter().persisted, vec![(b, coord(110), 110)]);
}

/// ADR-119 example 5: a crash after a snapshot commit (and mid-batch
/// for another pool) resumes from the per-pool cursors — no committed
/// pool is re-snapshotted, and the stale `Snapshotting` pool returns
/// to pending.
#[test]
fn crash_after_snapshot_commit_resumes_from_cursors() {
    let (a, b) = (pool(1), pool(2));
    let adapter1 = FakeAdapter::new(&[100, 100]);
    let mut first = coordinator(adapter1, FakeStore::default(), 1, &[a, b]);
    first.step().expect("snapshot step");
    assert_eq!(first.store().cursor(a).snapshot(), Some(coord(100)));
    first.store_mut().begin_snapshot(&[b]).expect("begin b");
    let (_adapter1, store) = first.into_parts();

    let mut adapter2 = FakeAdapter::new(&[130, 130, 131, 131]);
    adapter2.events = vec![
        FakeAdapter::event(a, 101, 3, 5),
        FakeAdapter::event(a, 102, 1, 6),
    ];
    let mut second = coordinator(adapter2, store, 16, &[a, b]);
    let report = second.run_until_complete(10).expect("complete");

    assert!(report.is_complete_for(coord(131)));
    assert_eq!(
        second.adapter().applied,
        vec![(a, 101, 3, 5), (a, 102, 1, 6)]
    );
    // A was never re-snapshotted; B recovered from stale Snapshotting
    // and snapshotted once, at the fresh pin.
    assert_eq!(second.store().cursor(a).snapshot(), Some(coord(100)));
    assert_eq!(second.store().cursor(b).snapshot(), Some(coord(130)));
    assert_eq!(second.adapter().persisted, vec![(b, coord(130), 130)]);
    assert!(second.trace().iter().any(|entry| matches!(
        entry,
        CoordinatorTrace::PoolsMarkedResnapshotRequired {
            reason: ResnapshotReason::StaleSnapshotting,
            subjects,
        } if subjects.contains(&b)
    )));
}

/// ADR-119 example 6: a pool whose hashes were orphaned by a reorg
/// resnapshots at a fresh pin; a canonical sibling's evidence is
/// untouched apart from its own coverage advance.
#[test]
fn reorg_orphaned_pool_resnapshots_while_canonical_sibling_is_untouched() {
    let (a, b) = (pool(1), pool(2));
    let mut adapter = FakeAdapter::new(&[110, 110]);
    adapter.hash_overrides.insert(100, B256::repeat_byte(0xEE));
    let store = FakeStore::seeded(vec![snapshotted(a, 100), snapshotted(b, 90)]);
    let mut coordinator = coordinator(adapter, store, 16, &[a, b]);

    coordinator.step().expect("step");

    assert!(coordinator.trace().iter().any(|entry| matches!(
        entry,
        CoordinatorTrace::PoolsMarkedResnapshotRequired {
            reason: ResnapshotReason::OrphanedHash,
            subjects,
        } if subjects == &vec![a]
    )));
    assert_eq!(coordinator.store().cursor(b).snapshot(), Some(coord(90)));
    assert_eq!(
        coordinator.store().cursor(b).synced_through(),
        Some(coord(110))
    );
    assert_eq!(coordinator.store().cursor(a).snapshot(), Some(coord(110)));
    assert_eq!(coordinator.adapter().persisted, vec![(a, coord(110), 110)]);
}

/// Millions of legacy cursors share the same snapshot/coverage
/// coordinates. The reorg scan must ask the chain for a block hash once per
/// unique block, not once per cursor, while still inspecting every cursor.
#[test]
fn many_cursors_sharing_coordinates_share_one_canonical_hash_lookup_per_block() {
    let subjects: Vec<PoolSubject> = (1..=250).map(pool).collect();
    let adapter = FakeAdapter::new(&[120]);
    let store = FakeStore::seeded(
        subjects
            .iter()
            .map(|subject| {
                StoredCursor::new(
                    *subject,
                    PoolSyncState::CatchingUp,
                    Some(coord(100)),
                    Some(coord(90)),
                )
            })
            .collect(),
    );
    let mut coordinator = coordinator(adapter, store, 16, &subjects);

    assert_eq!(
        coordinator.step().expect("step"),
        StepOutcome::CaughtUpOnly { head: coord(120) }
    );

    let queries = &coordinator.adapter().hash_queries;
    assert_eq!(
        queries.iter().filter(|block| **block == 100).count(),
        1,
        "the shared snapshot block is read once: {queries:?}"
    );
    assert_eq!(
        queries.iter().filter(|block| **block == 90).count(),
        1,
        "the shared coverage block is read once: {queries:?}"
    );
    assert_eq!(
        queries.iter().filter(|block| **block == 120).count(),
        1,
        "the catch-up head is still verified once: {queries:?}"
    );
    assert_eq!(queries.len(), 3, "one lookup per unique block: {queries:?}");
}

/// Deduping by block must still compare each block's own canonical
/// hash; a differing hash orphans only the cursors on that block.
#[test]
fn a_differing_hash_on_one_shared_block_orphans_only_that_groups_cursors() {
    let group_a: Vec<PoolSubject> = (1..=60).map(pool).collect();
    let group_b: Vec<PoolSubject> = (61..=120).map(pool).collect();
    let mut adapter = FakeAdapter::new(&[120, 120]);
    adapter.hash_overrides.insert(90, B256::repeat_byte(0xEE));
    let mut cursors: Vec<StoredCursor> = group_a
        .iter()
        .map(|subject| {
            StoredCursor::new(
                *subject,
                PoolSyncState::CatchingUp,
                Some(coord(100)),
                Some(coord(90)),
            )
        })
        .collect();
    cursors.extend(group_b.iter().map(|subject| {
        StoredCursor::new(
            *subject,
            PoolSyncState::CatchingUp,
            Some(coord(100)),
            Some(coord(95)),
        )
    }));
    let store = FakeStore::seeded(cursors);
    let all: Vec<PoolSubject> = group_a.iter().chain(&group_b).copied().collect();
    let mut coordinator = coordinator(adapter, store, 16, &all);

    coordinator.step().expect("step");

    assert!(coordinator.trace().iter().any(|entry| matches!(
        entry,
        CoordinatorTrace::PoolsMarkedResnapshotRequired {
            reason: ResnapshotReason::OrphanedHash,
            subjects,
        } if subjects == &group_a
    )));
    let queries = &coordinator.adapter().hash_queries;
    assert_eq!(queries.iter().filter(|block| **block == 90).count(), 1);
    assert_eq!(queries.iter().filter(|block| **block == 95).count(), 1);
    assert_eq!(queries.iter().filter(|block| **block == 100).count(), 1);
}

/// HOJWVZ: an ordinary scan transport/cap error (not the typed
/// `EventRangeUnavailable` refusal) propagates without mass-marking live
/// cursors for resnapshot.
#[test]
fn a_scan_transport_error_does_not_mark_live_cursors_for_resnapshot() {
    let (a, b) = (pool(1), pool(2));
    let mut adapter = FakeAdapter::new(&[110]);
    adapter.faults.scan_error = Some(AdapterError::Other(
        "the V4 event scan failed: RPC error: -32602 - query exceeds max results 20000".to_string(),
    ));
    let store = FakeStore::seeded(vec![snapshotted(a, 100), snapshotted(b, 100)]);
    let mut coordinator = coordinator(adapter, store, 16, &[a, b]);

    let error = coordinator.step().expect_err("the scan error propagates");
    assert!(matches!(
        error,
        CoordinatorError::Adapter(AdapterError::Other(_))
    ));
    for subject in [a, b] {
        let cursor = coordinator.store().cursor(subject);
        assert_eq!(cursor.state(), PoolSyncState::CatchingUp);
        assert_eq!(cursor.snapshot(), Some(coord(100)));
        assert_eq!(cursor.synced_through(), Some(coord(100)));
    }
    assert!(
        !coordinator.trace().iter().any(|entry| matches!(
            entry,
            CoordinatorTrace::PoolsMarkedResnapshotRequired { .. }
        )),
        "a transport/cap error must not resnapshot live pools"
    );
}

/// ADR-119 D2/D10 at the interface: every snapshot subcall the
/// coordinator drives carries the explicit batch pin — the fake
/// recorded no other spelling because the API offers none.
#[test]
fn every_snapshot_read_carries_the_explicit_batch_pin() {
    let subject = pool(1);
    let adapter = FakeAdapter::new(&[100, 100, 101, 101]);
    let mut coordinator = coordinator(adapter, FakeStore::default(), 16, &[subject]);

    let report = coordinator.run_until_complete(10).expect("complete");

    assert!(report.is_complete_for(coord(101)));
    assert_eq!(coordinator.adapter().read_pins, vec![coord(100)]);
    assert_eq!(
        coordinator.store().cursor(subject).snapshot(),
        Some(coord(100))
    );
}

/// A pin selected behind a recorded discard (or behind the catch-up
/// head) is refused before anything begins: the batch stays pending
/// and uncommitted.
#[test]
fn stale_pin_behind_a_pending_discard_is_refused() {
    let (a, b) = (pool(1), pool(2));
    let mut adapter = FakeAdapter::new(&[110, 105]);
    adapter.events = vec![FakeAdapter::event(b, 105, 1, 9)];
    let store = FakeStore::seeded(vec![snapshotted(a, 100)]);
    let mut coordinator = coordinator(adapter, store, 16, &[a, b]);

    let error = coordinator.step().expect_err("stale pin refused");

    assert!(matches!(
        error,
        CoordinatorError::StalePin { pin, required_block: 110 } if pin == coord(105)
    ));
    assert_eq!(
        coordinator.store().cursor(b).state(),
        PoolSyncState::Pending
    );
    assert_eq!(coordinator.adapter().persisted, []);
}

/// A crash between the event apply and the coverage advance leaves the
/// receipt committed: the restarted coordinator classifies the
/// re-delivered event as a duplicate instead of applying it twice or
/// mistaking it for a late arrival (ADR-119 D4).
#[test]
fn receipt_makes_a_redelivery_a_duplicate_across_a_restart() {
    let subject = pool(1);
    let mut adapter = FakeAdapter::new(&[110]);
    adapter.events = vec![FakeAdapter::event(subject, 105, 4, 11)];
    let store = FakeStore::seeded(vec![snapshotted(subject, 100)]);
    let mut first = coordinator(adapter, store, 16, &[subject]);

    // The crash window: apply + receipt commit, coverage does not.
    let mut noop = |_family: Option<&rusqlite::Connection>| Ok(());
    first
        .store_mut()
        .apply_events_atomically(
            &mut noop,
            &[(subject, vec![EventPosition::new(105, 4)])],
            &CoverageAdvance::none(coord(100)),
            &[],
            None,
        )
        .expect("receipt committed");
    assert_eq!(
        first.store().cursor(subject).synced_through(),
        Some(coord(100)),
        "coverage has not advanced yet"
    );
    let (adapter, store) = first.into_parts();

    let mut second = coordinator(adapter, store, 16, &[subject]);
    second.step().expect("restart step");

    assert_eq!(
        second.adapter().applied,
        [],
        "the re-delivered event must not apply again"
    );
    assert!(second.trace().iter().any(|entry| matches!(
        entry,
        CoordinatorTrace::EventDuplicateSkipped { subject: s, block_number: 105, log_index: 4 }
            if *s == subject
    )));
    assert_eq!(
        second.store().cursor(subject).synced_through(),
        Some(coord(110))
    );
    assert_eq!(second.store().cursor(subject).state(), PoolSyncState::Ready);
}

/// A family write that refuses leaves neither family rows nor cursor
/// coordinates: the batch returns to pending and nothing is certified
/// (ADR-119 D2).
#[test]
fn a_refused_family_write_rolls_the_batch_back_with_no_cursor_move() {
    let subject = pool(1);
    let mut adapter = FakeAdapter::new(&[100, 100, 101, 101]);
    adapter.faults.persist = true;
    let mut coordinator = coordinator(adapter, FakeStore::default(), 16, &[subject]);

    let error = coordinator.step().expect_err("persist refusal surfaces");

    assert!(matches!(error, CoordinatorError::Adapter(_)));
    assert_eq!(
        coordinator.adapter().persisted,
        [],
        "no family row survives a failed batch"
    );
    let cursor = coordinator.store().cursor(subject);
    assert_eq!(cursor.snapshot(), None, "no cursor coordinate is certified");
    assert_eq!(cursor.synced_through(), None);
    assert_eq!(cursor.state(), PoolSyncState::ResnapshotRequired);
}

/// Durable enumeration: a pool the store already holds is caught up
/// even though this process was never told about it — the store's rows
/// are the authority, not a caller-remembered list (ADR-119 D9).
#[test]
fn store_enumeration_catches_up_a_pool_the_caller_never_listed() {
    let (known, recovered) = (pool(1), pool(2));
    let adapter = FakeAdapter::new(&[120]);
    let store = FakeStore::seeded(vec![snapshotted(known, 100), snapshotted(recovered, 100)]);
    // The caller names only `known`; `recovered` exists only in the store.
    let mut coordinator = coordinator(adapter, store, 16, &[known]);

    coordinator.step().expect("step");

    assert_eq!(
        coordinator.store().cursor(recovered).synced_through(),
        Some(coord(120)),
        "a store-only pool advances through durable enumeration"
    );
    assert_eq!(
        coordinator.store().cursor(known).synced_through(),
        Some(coord(120))
    );
}

/// A committed batch states the same pin in the family rows and the
/// cursor: the store's atomic door is the only path the coordinator
/// takes, so the two cannot disagree (ADR-119 D2).
#[test]
fn a_committed_batch_states_the_same_pin_in_family_rows_and_cursor() {
    let subject = pool(1);
    let adapter = FakeAdapter::new(&[100, 100]);
    let mut coordinator = coordinator(adapter, FakeStore::default(), 16, &[subject]);

    let outcome = coordinator.step().expect("snapshot step");

    assert!(matches!(outcome, StepOutcome::Snapshotted { .. }));
    let (subject_read, pin, payload) = coordinator.adapter().persisted[0];
    let cursor = coordinator.store().cursor(subject);
    assert_eq!(subject_read, subject);
    assert_eq!(cursor.snapshot(), Some(pin));
    assert_eq!(payload, pin.block_number());
}

/// ADR-119 example 7 (boundary-1 finding B1-SC1): an `Initialize`-style
/// discovery event registers the pool as `Discovered` in canonical order,
/// derived completeness becomes incomplete at that instant, the pool is
/// snapshotted by a later fresh-pin batch it was not part of at dispatch,
/// and it then catches up to `Ready`. A restart between discovery and
/// snapshot must recover the pool from the store alone (B1-C3).
#[test]
fn a_discovery_event_registers_the_pool_and_a_later_batch_snapshots_it() {
    let (known, discovered) = (pool(1), pool(2));
    // Heads: 110 is the catch-up head that carries the discovery, 112 is
    // the pin of the snapshot phase in the same step, then 120 for the
    // catch-up that finishes both pools.
    let mut adapter = FakeAdapter::new(&[110, 112, 120, 120]);
    // Initialize names the pool it creates: the event's own subject is the
    // new pool, and it is discarded because that pool is still pending.
    adapter.events = vec![
        FakeAdapter::event(known, 104, 1, 5),
        FakeAdapter::event(discovered, 105, 2, 6).with_discovery(discovered),
    ];
    let store = FakeStore::seeded(vec![snapshotted(known, 100)]);
    // The caller knows only `known`; `discovered` enters through the event.
    let mut first_leg = coordinator(adapter, store, 16, &[known]);

    let outcome = first_leg.step().expect("step with discovery");

    // The discovery was traced before the batch that snapshotted it.
    let discovered_at = first_leg
        .trace()
        .iter()
        .position(|entry| {
            matches!(
                entry,
                CoordinatorTrace::PoolDiscovered { subject } if *subject == discovered
            )
        })
        .expect("discovery traced");
    let committed_at = first_leg
        .trace()
        .iter()
        .position(|entry| {
            matches!(
                entry,
                CoordinatorTrace::SnapshotCommitted { subjects, .. }
                    if subjects.contains(&discovered)
            )
        })
        .expect("the discovered pool is snapshotted");
    assert!(
        discovered_at < committed_at,
        "the discovery precedes the batch that snapshots the pool"
    );
    // The snapshot pin postdates the discarded event, so the snapshot
    // state already includes that event's effect (D5/D6).
    assert_eq!(
        outcome,
        StepOutcome::Snapshotted {
            pin: coord(112),
            subjects: vec![discovered],
        }
    );
    // The creation event is APPLIED, not discarded: its apply writes the
    // family row the registration door demands, and the row, the
    // `Discovered` cursor and the receipt commit together (B4-C3).
    assert!(first_leg.trace().iter().any(|entry| matches!(
        entry,
        CoordinatorTrace::EventApplied { subject, block_number: 105, .. }
            if *subject == discovered
    )));
    // At this instant the exchange is NOT complete: the new pool is
    // pending, even though the pre-existing pool was already snapshotted.
    let midway = first_leg.report().expect("report");
    assert_eq!(midway.total(), 2);
    assert_eq!(
        midway.ready(),
        1,
        "the pre-existing pool is already caught up"
    );
    assert_eq!(
        midway.incomplete_count(),
        1,
        "the discovered pool alone makes the exchange incomplete"
    );
    assert!(!midway.is_complete_for(coord(110)));

    // RESTART between discovery and snapshot: a new coordinator is told
    // about `known` only, and must recover `discovered` from the store.
    let (adapter, store) = first_leg.into_parts();
    let mut restarted = coordinator(adapter, store, 16, &[known]);
    let report = restarted.run_until_complete(8).expect("complete");

    assert_eq!(
        restarted.store().cursor(discovered).state(),
        PoolSyncState::Ready
    );
    assert_eq!(
        restarted.store().cursor(discovered).snapshot(),
        Some(coord(112))
    );
    assert!(report.is_complete_for(coord(120)));
    assert_eq!(report.incomplete_count(), 0);
}

/// Boundary-1 finding B1-C1 residual: a snapshot taken at the CURRENT
/// canonical head must still reach `Ready` when the chain never advances.
/// `run_until_complete` therefore terminates instead of spending its step
/// budget on no-op passes, which is only possible because coverage
/// re-evaluates readiness at an unchanged coordinate (the db lane's
/// `advance_coverage_on` fix); the skip-only door would loop here.
#[test]
fn a_constant_head_reaches_ready_instead_of_looping() {
    let subject = pool(1);
    // One constant head for every draw: catch-up and the snapshot pin are
    // the same block, and the chain never moves again.
    let adapter = FakeAdapter::new(&[100]);
    let mut coordinator = coordinator(adapter, FakeStore::default(), 16, &[subject]);

    let report = coordinator
        .run_until_complete(8)
        .expect("constant head completes");

    assert_eq!(
        coordinator.store().cursor(subject).state(),
        PoolSyncState::Ready
    );
    assert_eq!(
        coordinator.store().cursor(subject).synced_through(),
        Some(coord(100))
    );
    assert_eq!(
        coordinator.store().cursor(subject).snapshot(),
        Some(coord(100))
    );
    assert!(report.is_complete_for(coord(100)));
    assert_eq!(report.incomplete_count(), 0);
    assert_eq!(report.min_synced_through(), Some(coord(100)));
}

/// ADR-119 acceptance example 13 (B2-C3 retention bound): a position above
/// the snapshot pin but older than the receipt horizon is UNVERIFIABLE, not
/// a late arrival. It is skipped with its own distinct trace entry and must
/// not force a resnapshot, because the evidence that would prove either way
/// was pruned by the same coverage advances that passed it.
#[test]
fn an_over_horizon_position_is_skipped_as_unverifiable_without_a_resnapshot() {
    let subject = pool(1);
    let horizon_floor = 9000 - RECEIPT_RETENTION_BLOCKS;
    assert!(
        2000 < horizon_floor,
        "the fixture position is beyond the horizon"
    );
    let mut adapter = FakeAdapter::new(&[9000]);
    adapter.events = vec![FakeAdapter::event(subject, 2000, 4, 5)];
    // Snapshotted at 100, coverage long since advanced to 9000, and no
    // receipt survives for a position that old.
    let store = FakeStore::seeded(vec![StoredCursor::new(
        subject,
        PoolSyncState::CatchingUp,
        Some(coord(100)),
        Some(coord(9000)),
    )]);
    let mut coordinator = coordinator(adapter, store, 16, &[subject]);

    coordinator.step().expect("step");

    assert!(
        coordinator.adapter().applied.is_empty(),
        "an unverifiable position is never applied"
    );
    assert_eq!(
        trace_count(
            coordinator.trace(),
            &CoordinatorTrace::EventUnverifiableSkipped {
                subject,
                block_number: 2000,
                log_index: 4,
            }
        ),
        1,
        "the skip carries its own distinct trace entry"
    );
    assert!(!coordinator.trace().iter().any(|entry| matches!(
        entry,
        CoordinatorTrace::PoolsMarkedResnapshotRequired { subjects, .. }
            if subjects.contains(&subject)
    )));
    assert_ne!(
        coordinator.store().cursor(subject).state(),
        PoolSyncState::ResnapshotRequired,
        "an aged-out position must not demand a resnapshot"
    );
    assert_eq!(
        coordinator.store().receipt_positions(subject),
        [],
        "no receipt is recorded for a skipped position"
    );
}

/// Boundary-1 finding B2-C1: two copies of the SAME position delivered by
/// one scan must mutate the family state exactly once. The copies here are
/// ADJACENT after the canonical sort, so the second is recognised as
/// already sequenced by the scan itself.
#[test]
fn adjacent_same_scan_duplicates_mutate_the_family_once() {
    let subject = pool(1);
    let mut adapter = FakeAdapter::new(&[110]);
    adapter.events = vec![
        FakeAdapter::event(subject, 105, 1, 5),
        FakeAdapter::event(subject, 105, 1, 5),
    ];
    let store = FakeStore::seeded(vec![snapshotted(subject, 100)]);
    let mut coordinator = coordinator(adapter, store, 16, &[subject]);

    coordinator.step().expect("one step");

    assert_eq!(
        coordinator.adapter().applied,
        vec![(subject, 105, 1, 5)],
        "the family mutation happens exactly once"
    );
    assert_eq!(
        coordinator.store().receipt_positions(subject),
        vec![(105, 1)],
        "exactly one receipt is recorded"
    );
    assert_eq!(
        trace_count(
            coordinator.trace(),
            &CoordinatorTrace::EventApplied {
                subject,
                block_number: 105,
                log_index: 1,
            }
        ),
        1
    );
    assert_eq!(
        trace_count(
            coordinator.trace(),
            &CoordinatorTrace::EventDuplicateSkipped {
                subject,
                block_number: 105,
                log_index: 1,
            }
        ),
        1
    );
}

/// Boundary-1 finding B2-C1, non-adjacent shape: another pool's event sits
/// between the two copies in the canonical order, so only explicit
/// position tracking can catch the repeat.
#[test]
fn non_adjacent_same_scan_duplicates_mutate_the_family_once() {
    let (a, b) = (pool(1), pool(2));
    let mut adapter = FakeAdapter::new(&[110]);
    adapter.events = vec![
        FakeAdapter::event(a, 105, 1, 5),
        FakeAdapter::event(b, 105, 1, 7),
        FakeAdapter::event(a, 105, 1, 5),
    ];
    let store = FakeStore::seeded(vec![snapshotted(a, 100), snapshotted(b, 100)]);
    let mut coordinator = coordinator(adapter, store, 16, &[a, b]);

    coordinator.step().expect("one step");

    let applied = coordinator.adapter().applied.clone();
    assert_eq!(
        applied.iter().filter(|(subject, ..)| *subject == a).count(),
        1,
        "pool A's duplicate is not applied twice"
    );
    assert_eq!(applied.len(), 2, "both pools apply their own event once");
    assert_eq!(coordinator.store().receipt_positions(a), vec![(105, 1)]);
    assert_eq!(coordinator.store().receipt_positions(b), vec![(105, 1)]);
    assert_eq!(
        trace_count(
            coordinator.trace(),
            &CoordinatorTrace::EventDuplicateSkipped {
                subject: a,
                block_number: 105,
                log_index: 1,
            }
        ),
        1
    );
}

/// B4-C1: a committed coordinate ABOVE the selected head was written on a
/// branch the chain has rewound away from. It is classified as orphaned
/// BEFORE any hash read — the adapter cannot answer for a block the branch
/// no longer reaches — so the pass neither aborts on the read nor leaves the
/// pool live against the lower head. The pool resnapshots at the lower pin.
#[test]
fn a_coordinate_above_the_selected_head_resnapshots_at_the_lower_pin() {
    let subject = pool(1);
    let mut adapter = FakeAdapter::new(&[120, 120, 121, 121]);
    adapter.strict_heads = true;
    let store = FakeStore::seeded(vec![snapshotted(subject, 150)]);
    let mut coordinator = coordinator(adapter, store, 16, &[subject]);

    let report = coordinator
        .run_until_complete(6)
        .expect("the rewind recovers instead of aborting");

    assert!(
        !coordinator.adapter().hash_queries.contains(&150),
        "an above-head coordinate is classified without a hash read: {:?}",
        coordinator.adapter().hash_queries
    );
    assert!(coordinator.trace().iter().any(|entry| matches!(
        entry,
        CoordinatorTrace::PoolsMarkedResnapshotRequired {
            reason: ResnapshotReason::OrphanedAboveHead,
            subjects,
        } if subjects.contains(&subject)
    )));
    assert_eq!(
        coordinator.store().cursor(subject).snapshot(),
        Some(coord(120)),
        "the pool is resnapshotted at the lower fresh pin"
    );
    assert_eq!(
        coordinator.store().cursor(subject).synced_through(),
        Some(coord(121))
    );
    assert_eq!(
        coordinator.store().cursor(subject).state(),
        PoolSyncState::Ready
    );
    assert!(report.is_complete_for(coord(121)));
}

/// B4-C2: a pending discard raises a lower bound on that pool's next pin.
/// The bound belongs to the state it bounded — the commit that snapshots the
/// pool clears it, and a rewind clears the bounds recorded against the
/// abandoned branch. Without either, a valid lower canonical pin stays
/// refused as `StalePin` for the rest of the process.
#[test]
fn a_discard_then_a_lower_head_resnapshots_instead_of_refusing_a_stale_pin() {
    let (a, b, c) = (pool(1), pool(2), pool(3));
    let mut adapter = FakeAdapter::new(&[110, 110]);
    adapter.events = vec![
        FakeAdapter::event(b, 105, 1, 9),
        FakeAdapter::event(c, 108, 1, 4),
    ];
    let store = FakeStore::seeded(vec![snapshotted(a, 100)]);
    // One pool per batch: only `b` commits in the first pass, so `c` keeps
    // the guard its discard raised.
    let mut coordinator = coordinator(adapter, store, 1, &[a, b, c]);

    assert_eq!(
        coordinator.step().expect("first step"),
        StepOutcome::Snapshotted {
            pin: coord(110),
            subjects: vec![b],
        },
        "the discard guard is cleared by the commit that includes the event"
    );

    // The chain rewinds to 104: `a` and `b` are above the new head (so the
    // rewind is detected) and `c`'s guard at 108 belongs to the abandoned
    // branch. Both guards must be gone or the pin at 104 is refused.
    for expected in [vec![a], vec![b], vec![c]] {
        coordinator.adapter_mut().heads.push_back(coord(104));
        coordinator.adapter_mut().heads.push_back(coord(104));
        let outcome = coordinator.step().expect("the rewind is not a stale pin");
        assert_eq!(
            outcome,
            StepOutcome::Snapshotted {
                pin: coord(104),
                subjects: expected,
            }
        );
    }
    for subject in [a, b, c] {
        assert_eq!(
            coordinator.store().cursor(subject).snapshot(),
            Some(coord(104)),
            "every pool resnapshotted at the lower pin"
        );
    }
    assert!(
        !coordinator
            .trace()
            .iter()
            .any(|entry| matches!(entry, CoordinatorTrace::SnapshotBatchAborted { .. })),
        "no batch aborted on the way down"
    );
}

/// B4-C2, the other half: a discard the SAME canonical sequence still
/// requires keeps its guard, so a pin behind it is refused and the pool stays
/// pending and uncommitted.
#[test]
fn a_same_branch_discard_still_refuses_a_pin_behind_it() {
    let (a, b) = (pool(1), pool(2));
    let mut adapter = FakeAdapter::new(&[110, 106]);
    adapter.events = vec![FakeAdapter::event(b, 105, 1, 9)];
    let store = FakeStore::seeded(vec![snapshotted(a, 100)]);
    let mut coordinator = coordinator(adapter, store, 16, &[a, b]);

    let error = coordinator
        .step()
        .expect_err("a same-branch pin behind the discard is refused");

    assert!(matches!(
        error,
        CoordinatorError::StalePin { pin, required_block: 110 } if pin == coord(106)
    ));
    assert_eq!(
        coordinator.store().cursor(b).state(),
        PoolSyncState::Pending
    );
    assert_eq!(coordinator.adapter().persisted, []);
    assert!(coordinator.trace().iter().any(|entry| matches!(
        entry,
        CoordinatorTrace::EventDiscardedForPending { subject, block_number: 105, .. }
            if *subject == b
    )));
}

/// B4-S1: failing to verify the NEW head is an uncommitted chunk abort that
/// invalidates NO existing evidence. A head-only mismatch writes nothing and
/// marks no pool for a resnapshot, so a transient read failure cannot fleet
/// every pool into a fresh snapshot and drop its duplicate-detection window.
#[test]
fn a_head_verification_failure_marks_no_pool_for_resnapshot() {
    let subject = pool(1);
    let mut adapter = FakeAdapter::new(&[110]);
    adapter.hash_overrides.insert(110, B256::repeat_byte(0xEE));
    let store = FakeStore::seeded(vec![snapshotted(subject, 100)]);
    let mut coordinator = coordinator(adapter, store, 16, &[subject]);

    let outcome = coordinator
        .step()
        .expect("a head-only mismatch is a scoped outcome, not an error");

    assert_eq!(outcome, StepOutcome::CaughtUpOnly { head: coord(110) });
    assert!(coordinator.trace().iter().any(|entry| matches!(
        entry,
        CoordinatorTrace::CatchUpHeadUnverified { head } if *head == coord(110)
    )));
    assert!(
        !coordinator.trace().iter().any(|entry| matches!(
            entry,
            CoordinatorTrace::PoolsMarkedResnapshotRequired { .. }
        )),
        "no pool's evidence is invalidated by a failed head verification"
    );
    let cursor = coordinator.store().cursor(subject);
    assert_eq!(cursor.state(), PoolSyncState::CatchingUp);
    assert_eq!(cursor.synced_through(), Some(coord(100)));
    assert_eq!(cursor.snapshot(), Some(coord(100)));
    assert_eq!(coordinator.adapter().persisted, []);
}

/// B4-C4: the fake's receipt handling matches the shipped v17 doors, so a
/// coordinator test that relies on it is testing the shipped semantics: a
/// commit deletes EVERY receipt for the committed subject, a resnapshot
/// marking deletes every receipt for the marked subject, and a coverage
/// advance prunes below the retention horizon.
#[test]
fn fake_store_invalidates_receipts_like_the_shipped_doors() {
    let (a, b, c, d) = (pool(1), pool(2), pool(3), pool(4));
    let mut store = FakeStore::seeded(vec![
        snapshotted(a, 100),
        snapshotted(b, 100),
        snapshotted(c, 9000),
        StoredCursor::new(d, PoolSyncState::Pending, None, None),
    ]);
    let positions = |blocks: &[u64]| -> Vec<EventPosition> {
        blocks
            .iter()
            .map(|block| EventPosition::new(*block, 1))
            .collect()
    };
    let mut noop = |_family: Option<&rusqlite::Connection>| Ok(());
    store
        .apply_events_atomically(
            &mut noop,
            &[
                (a, positions(&[101, 102])),
                (b, positions(&[101])),
                (c, positions(&[2000, 9000])),
                (d, positions(&[50])),
            ],
            &CoverageAdvance::none(coord(100)),
            &[],
            None,
        )
        .expect("receipts recorded");
    assert_eq!(store.receipt_positions(a), vec![(101, 1), (102, 1)]);

    store.begin_snapshot(&[d]).expect("begin d");
    store.commit_snapshot(coord(150), &[d]).expect("commit d");
    assert_eq!(
        store.receipt_positions(d),
        [],
        "a commit deletes every receipt for its subject"
    );
    assert_eq!(
        store.receipt_positions(b),
        vec![(101, 1)],
        "a sibling's receipts are untouched"
    );
    assert_eq!(
        store.receipt_positions(a),
        vec![(101, 1), (102, 1)],
        "a sibling's receipts are untouched"
    );

    store.mark_resnapshot_required(&[b]).expect("mark b");
    assert_eq!(
        store.receipt_positions(b),
        [],
        "marking deletes every receipt for its subject"
    );

    // `c` advances to 10_000, so the horizon floor is 10_000 -
    // RECEIPT_RETENTION_BLOCKS: the receipt at 2000 is below it, the one at
    // 9000 is not.
    store
        .advance_coverage(&[c], coord(10_000), coord(10_000))
        .expect("advance c");
    assert_eq!(
        store.receipt_positions(c),
        vec![(9000, 1)],
        "coverage advance prunes below the retention horizon"
    );
}

/// B5-C3: a hash read that fails while the batch PIN is verified mid-step
/// must return the batch to pending. A batch left `Snapshotting` is
/// excluded from `pending_batch`, so a direct `step` loop would never
/// retry those subjects — only the separate recovery entry point would.
#[test]
fn a_pin_hash_read_failure_returns_the_batch_to_pending() {
    let subject = pool(1);
    // The empty-live catch-up verifies head 100; the batch pin at 110 is the
    // hash read that fails.
    let mut adapter = FakeAdapter::new(&[100, 110, 110, 110]);
    adapter.faults.hash_read_at = Some(110);
    let store = FakeStore::seeded(vec![StoredCursor::new(
        subject,
        PoolSyncState::Pending,
        None,
        None,
    )]);
    let mut coordinator = coordinator(adapter, store, 16, &[subject]);

    let error = coordinator.step().expect_err("the pin hash read failed");

    assert!(
        matches!(error, CoordinatorError::Adapter(AdapterError::Other(_))),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        coordinator.store().pending_batch(16).expect("pending"),
        vec![subject],
        "the aborted batch is pending again, not stuck in snapshotting"
    );
    assert_eq!(
        coordinator.store().cursor(subject).state(),
        PoolSyncState::ResnapshotRequired
    );
    assert!(coordinator.trace().iter().any(|entry| matches!(
        entry,
        CoordinatorTrace::SnapshotBatchAborted { subjects, .. } if subjects.contains(&subject)
    )));

    // The next direct step retries the same subject at the same pin.
    assert_eq!(
        coordinator
            .step()
            .expect("retry after the transient failure"),
        StepOutcome::Snapshotted {
            pin: coord(110),
            subjects: vec![subject],
        }
    );
}

/// B5-C1: a chunk whose family apply fails rolls its coverage back, so the
/// next canonical head can rewind below every stored coordinate. The
/// pending-discard guard that failed chunk recorded names a block on the
/// abandoned branch: nothing live sits above the new head, and the guard
/// must die with the branch it was recorded on, so the next step snapshots
/// at a valid pin instead of refusing it as `StalePin` forever.
#[test]
fn a_rolled_back_chunk_guard_does_not_refuse_a_rewound_head() {
    let (pending, live) = (pool(1), pool(2));
    // Step 1 selects head 110 and the apply refuses, so no coverage moves.
    // Step 2 selects head 100 — below the discarded block — and both the
    // catch-up head and the pin are that rewound head.
    let mut adapter = FakeAdapter::new(&[110, 100, 100]);
    adapter.faults.apply = true;
    adapter.events = vec![
        FakeAdapter::event(pending, 105, 1, 7),
        FakeAdapter::event(live, 108, 2, 9),
    ];
    let store = FakeStore::seeded(vec![
        snapshotted(live, 100),
        StoredCursor::new(pending, PoolSyncState::Pending, None, None),
    ]);
    let mut coordinator = coordinator(adapter, store, 16, &[pending, live]);

    let error = coordinator.step().expect_err("the family apply refused");

    assert!(
        matches!(error, CoordinatorError::Adapter(AdapterError::Other(_))),
        "unexpected error: {error:?}"
    );
    // The failed chunk recorded the discard but rolled its coverage back, so
    // no live cursor is above the rewound head.
    assert!(coordinator.trace().iter().any(|entry| matches!(
        entry,
        CoordinatorTrace::EventDiscardedForPending { subject, block_number: 105, .. }
            if *subject == pending
    )));
    assert_eq!(
        coordinator.store().cursor(live).synced_through(),
        Some(coord(100))
    );

    // Without the branch invalidation this refuses with StalePin
    // { pin: coord(100), required_block: 105 }.
    let outcome = coordinator.step().expect("a valid pin after the rewind");

    assert_eq!(
        outcome,
        StepOutcome::Snapshotted {
            pin: coord(100),
            subjects: vec![pending],
        }
    );
    assert!(coordinator.trace().iter().any(|entry| matches!(
        entry,
        CoordinatorTrace::DiscardedThroughInvalidated { subject, block_number: 105 }
            if *subject == pending
    )));
}

/// B5-C1 (negative): a guard the SAME canonical sequence still needs is not
/// cleared. A pin behind it stays refused, and no invalidation is traced.
#[test]
fn a_same_branch_discard_survives_and_still_refuses_a_pin_behind_it() {
    let (pending, live) = (pool(1), pool(2));
    // Step 1 records the discard at 105 on head 110's branch and aborts the
    // snapshot for pruning, so the guard must outlive the abort. Step 2 stays
    // on that branch and draws a pin behind the required block.
    let mut adapter = FakeAdapter::new(&[110, 110, 110, 104]);
    adapter.prune_once_at_block = Some(110);
    adapter.events = vec![FakeAdapter::event(pending, 105, 1, 7)];
    let store = FakeStore::seeded(vec![
        snapshotted(live, 110),
        StoredCursor::new(pending, PoolSyncState::Pending, None, None),
    ]);
    let mut coordinator = coordinator(adapter, store, 16, &[pending, live]);

    let first = coordinator.step().expect("a pruned pin aborts the batch");
    assert_eq!(
        first,
        StepOutcome::SnapshotAborted {
            pin: coord(110),
            reason: AbortReason::PrunedState,
        }
    );

    let error = coordinator
        .step()
        .expect_err("a same-branch pin behind the discard is refused");

    assert!(matches!(
        error,
        CoordinatorError::StalePin { pin, required_block: 110 } if pin == coord(104)
    ));
    assert!(
        !coordinator.trace().iter().any(|entry| matches!(
            entry,
            CoordinatorTrace::DiscardedThroughInvalidated { subject, .. } if *subject == pending
        )),
        "a guard at or below the selected head still bounds the pin"
    );
    assert_eq!(coordinator.adapter().persisted, []);
}

/// B5-C2: registration's row requirement is a property of the fake too. A
/// fake adapter whose family write creates no `pools` row is refused by the
/// fake store exactly as production `tx.register` refuses a pool with no
/// row: the fake no longer treats every applied discovery as row-backed.
#[test]
fn a_discovery_without_a_creation_row_is_refused_like_the_real_door() {
    let (known, discovered) = (pool(1), pool(2));
    let mut adapter = FakeAdapter::new(&[110]);
    adapter.create_rows = false;
    adapter.events = vec![FakeAdapter::event(discovered, 105, 1, 6).with_discovery(discovered)];
    let store = FakeStore::seeded(vec![snapshotted(known, 100)]);
    let mut coordinator = coordinator(adapter, store, 16, &[known]);

    let error = coordinator
        .step()
        .expect_err("the registration door demands the discovery's own row");

    assert!(
        matches!(
            error,
            CoordinatorError::Store(PoolSyncError::UnknownSubject { .. })
        ),
        "unexpected error: {error:?}"
    );
    // Nothing was certified, and the family rows a failed transaction wrote
    // are gone with it.
    assert_eq!(
        coordinator.store().subjects().expect("subjects"),
        vec![known]
    );
    assert_eq!(coordinator.store().rows(), BTreeSet::from([known]));
}

/// A zero batch limit is refused at construction, never preserved as
/// a silent no-op.
/// A live ~80k-pool discovery backlog fits inside the production
/// 8,192-pool batch plan (10 snapshot steps) and the coordinator's 256-step
/// budget instead of returning an honest `StepBudget` short of completion.
#[test]
fn an_eighty_thousand_pool_backlog_completes_within_the_production_step_budget() {
    const BACKLOG: usize = 80_000;
    const BACKLOG_SUBJECTS: i64 = 80_000;
    const BACKLOG_VIEW: u64 = 80_000;
    let subjects: Vec<PoolSubject> = (1..=BACKLOG_SUBJECTS).map(pool).collect();
    let cursors: Vec<StoredCursor> = subjects
        .iter()
        .map(|subject| StoredCursor::new(*subject, PoolSyncState::Pending, None, None))
        .collect();
    let batch_size = degenbot_pool_updater::coordinator_run::DEFAULT_SNAPSHOT_BATCH_SIZE;
    let max_steps = degenbot_pool_updater::coordinator_run::MAX_STEPS;
    let expected_steps = BACKLOG.div_ceil(batch_size);
    assert!(
        expected_steps <= max_steps,
        "production batch size must fit the backlog in {max_steps} steps: {expected_steps} needed"
    );
    // Two heads per step: the catch-up head and the snapshot pin.
    let heads = vec![110_u64; expected_steps * 2];
    let adapter = FakeAdapter::new(&heads);
    let store = FakeStore::seeded(cursors);
    let mut coordinator = coordinator(adapter, store, batch_size, &subjects);

    let view = coordinator
        .run_until_complete(max_steps)
        .expect("the full backlog completes within the step budget");

    assert_eq!(view.total(), BACKLOG_VIEW);
    assert_eq!(view.ready(), BACKLOG_VIEW);
    assert_eq!(view.incomplete_count(), 0);
    assert_eq!(view.min_synced_through(), Some(coord(110)));
    assert_eq!(
        coordinator.adapter().persisted.len(),
        BACKLOG,
        "every backlog pool was snapshotted at the pin"
    );
}

#[expect(clippy::doc_markdown)]
/// SCPDXK: a live catch-up larger than one chunk commits 100k blocks at a
/// time, advances exact canonical coverage, keeps CatchingUp until the final
/// chunk reaches the selected head, and does not re-apply lookback duplicates.
#[test]
fn bounded_catch_up_chunks_commit_canonical_coverage_and_reach_ready() {
    assert_eq!(degenbot_pool_updater::CATCH_UP_SCAN_CHUNK_BLOCKS, 100_000);
    let subject = pool(1);
    let mut adapter = FakeAdapter::new(&[250_000]);
    adapter.events = vec![
        FakeAdapter::event(subject, 50_000, 1, 1),
        FakeAdapter::event(subject, 100_000, 1, 2),
        FakeAdapter::event(subject, 100_001, 1, 3),
        FakeAdapter::event(subject, 249_000, 1, 4),
    ];
    let store = FakeStore::seeded(vec![snapshotted(subject, 0)]);
    let mut coordinator = coordinator(adapter, store, 16, &[subject]);

    // First bounded chunk: 0 -> 100_000, atomic coverage + receipt commit.
    assert!(matches!(
        coordinator.step().expect("chunk 1"),
        StepOutcome::CaughtUpOnly { .. }
    ));
    assert_eq!(coordinator.adapter().scan_throughs, vec![coord(100_000)]);
    let cursor = coordinator.store().cursor(subject);
    assert_eq!(cursor.snapshot(), Some(coord(0)));
    assert_eq!(cursor.synced_through(), Some(coord(100_000)));
    assert_eq!(cursor.state(), PoolSyncState::CatchingUp);
    assert_eq!(
        coordinator.adapter().applied,
        vec![(subject, 50_000, 1, 1), (subject, 100_000, 1, 2)]
    );
    assert!(coordinator.adapter().read_pins.is_empty());

    // Second bounded chunk: 100_000 -> 200_000; lookback redelivery of the
    // boundary event is skipped by its retained receipt, and the pruned
    // 50_000 receipt is skipped as unverifiable rather than re-applied.
    assert!(matches!(
        coordinator.step().expect("chunk 2"),
        StepOutcome::CaughtUpOnly { .. }
    ));
    assert_eq!(
        coordinator.adapter().scan_throughs,
        vec![coord(100_000), coord(200_000)]
    );
    let cursor = coordinator.store().cursor(subject);
    assert_eq!(cursor.synced_through(), Some(coord(200_000)));
    assert_eq!(cursor.state(), PoolSyncState::CatchingUp);
    assert_eq!(
        coordinator.adapter().applied,
        vec![
            (subject, 50_000, 1, 1),
            (subject, 100_000, 1, 2),
            (subject, 100_001, 1, 3),
        ]
    );

    // Final chunk reaches the selected fresh head: coverage becomes Ready.
    assert_eq!(
        coordinator.step().expect("final chunk"),
        StepOutcome::CaughtUpOnly {
            head: coord(250_000)
        }
    );
    assert_eq!(
        coordinator.adapter().scan_throughs,
        vec![coord(100_000), coord(200_000), coord(250_000)]
    );
    let cursor = coordinator.store().cursor(subject);
    assert_eq!(cursor.synced_through(), Some(coord(250_000)));
    assert_eq!(cursor.state(), PoolSyncState::Ready);
    assert_eq!(
        coordinator.adapter().applied,
        vec![
            (subject, 50_000, 1, 1),
            (subject, 100_000, 1, 2),
            (subject, 100_001, 1, 3),
            (subject, 249_000, 1, 4),
        ]
    );
}

/// SCPDXK: snapshotting is skipped while bounded catch-up is incomplete; the
/// pending batch runs only once the final chunk reaches the fresh head.
#[test]
fn snapshot_batch_waits_until_bounded_catch_up_reaches_the_head() {
    let live = pool(1);
    let pending = pool(2);
    let adapter = FakeAdapter::new(&[250_000]);
    let store = FakeStore::seeded(vec![
        snapshotted(live, 0),
        StoredCursor::new(pending, PoolSyncState::Pending, None, None),
    ]);
    let mut coordinator = coordinator(adapter, store, 16, &[live, pending]);

    for expected_through in [100_000_u64, 200_000_u64] {
        assert!(matches!(
            coordinator.step().expect("incomplete catch-up step"),
            StepOutcome::CaughtUpOnly { .. }
        ));
        assert_eq!(
            coordinator.store().cursor(live).synced_through(),
            Some(coord(expected_through))
        );
        assert_eq!(
            coordinator.store().cursor(pending).state(),
            PoolSyncState::Pending,
            "no snapshot begins while catch-up is incomplete"
        );
        assert!(coordinator.adapter().read_pins.is_empty());
        assert!(coordinator.adapter().persisted.is_empty());
    }

    assert!(matches!(
        coordinator.step().expect("complete catch-up step"),
        StepOutcome::Snapshotted { .. }
    ));
    assert_eq!(coordinator.adapter().read_pins, vec![coord(250_000)]);
    assert_eq!(
        coordinator.store().cursor(pending).state(),
        PoolSyncState::CatchingUp
    );
    assert_eq!(
        coordinator.store().cursor(live).state(),
        PoolSyncState::Ready
    );
}

/// SCPDXK: a bounded through whose canonical hash changes between derivation
/// and verification refuses the commit without advancing or invalidating any
/// live cursor.
#[test]
fn a_noncanonical_bounded_through_refuses_commit_without_invalidation() {
    let subject = pool(1);
    let mut adapter = FakeAdapter::new(&[150_000]);
    adapter.events = vec![FakeAdapter::event(subject, 50_000, 1, 1)];
    adapter.faults.hash_switch_after = Some((100_000, B256::repeat_byte(0xDD)));
    let store = FakeStore::seeded(vec![snapshotted(subject, 0)]);
    let mut coordinator = coordinator(adapter, store, 16, &[subject]);

    assert!(matches!(
        coordinator
            .step()
            .expect("noncanonical bounded through is a scoped refusal"),
        StepOutcome::CaughtUpOnly { .. }
    ));
    let cursor = coordinator.store().cursor(subject);
    assert_eq!(cursor.snapshot(), Some(coord(0)));
    assert_eq!(cursor.synced_through(), Some(coord(0)));
    assert_eq!(cursor.state(), PoolSyncState::CatchingUp);
    assert!(coordinator.adapter().applied.is_empty());
    assert!(coordinator.adapter().read_pins.is_empty());
    assert!(
        coordinator.trace().iter().any(|entry| matches!(
            entry,
            CoordinatorTrace::CatchUpHeadUnverified { head }
                if head.block_number() == 100_000
                    && head.block_hash() == hash_for(100_000)
        )),
        "the bounded through verification refusal is traced"
    );
    assert!(
        !coordinator.trace().iter().any(|entry| matches!(
            entry,
            CoordinatorTrace::PoolsMarkedResnapshotRequired { .. }
        )),
        "a noncanonical through must not invalidate live cursors"
    );
}

/// SCPDXK: after one bounded chunk commits, a fresh coordinator constructed
/// from the durable store resumes at the advanced floor and never re-applies
/// the earlier chunk's events.
#[test]
fn bounded_catch_up_resumes_from_a_committed_chunk_without_reapplying() {
    let subject = pool(1);
    let events = vec![
        FakeAdapter::event(subject, 50_000, 1, 1),
        FakeAdapter::event(subject, 150_000, 1, 2),
        FakeAdapter::event(subject, 249_000, 1, 3),
    ];
    let mut first_adapter = FakeAdapter::new(&[250_000]);
    first_adapter.events = events.clone();
    let store = FakeStore::seeded(vec![snapshotted(subject, 0)]);
    let mut first = coordinator(first_adapter, store, 16, &[subject]);
    first.step().expect("first chunk commits");
    assert_eq!(
        first.store().cursor(subject).synced_through(),
        Some(coord(100_000))
    );
    let (_, durable_store) = first.into_parts();

    let mut second_adapter = FakeAdapter::new(&[250_000]);
    second_adapter.events = events;
    let mut second = coordinator(second_adapter, durable_store, 16, &[subject]);
    second.step().expect("resumed chunk commits");
    assert_eq!(
        second.store().cursor(subject).synced_through(),
        Some(coord(200_000))
    );
    assert_eq!(
        second.adapter().applied,
        vec![(subject, 150_000, 1, 2)],
        "the restarted coordinator skips the prior lookback duplicate and applies only new events"
    );
    second.step().expect("final chunk commits");
    assert_eq!(
        second.store().cursor(subject).synced_through(),
        Some(coord(250_000))
    );
    assert_eq!(second.store().cursor(subject).state(), PoolSyncState::Ready);
}

/// An empty-registry scan has no events and no pools, yet its
/// verified scan frontier still persists atomically on every step.
#[test]
fn an_empty_registry_scan_advances_the_durable_frontier() {
    let adapter = FakeAdapter::new(&[100, 105]);
    let mut coordinator = coordinator(adapter, FakeStore::default(), 16, &[]);

    coordinator.step().expect("first empty scan");
    assert_eq!(
        coordinator.store().scan_frontier().expect("frontier"),
        Some(ScanFrontier::new(coord(100), ScanFrontierOrigin::Genesis))
    );
    coordinator.step().expect("second empty scan");
    assert_eq!(
        coordinator.store().scan_frontier().expect("frontier"),
        Some(ScanFrontier::new(coord(105), ScanFrontierOrigin::Genesis))
    );
}

/// A live no-event scan advances coverage AND the frontier in one
/// atomic commit; a later windowed scan keeps the frontier's sticky genesis
/// origin.
#[test]
fn a_no_event_live_scan_commits_coverage_and_frontier_with_sticky_genesis() {
    let subject = pool(1);
    let adapter = FakeAdapter::new(&[100, 110]);
    let store = FakeStore::seeded(vec![snapshotted(subject, 0)]);
    let mut coordinator = coordinator(adapter, store, 16, &[subject]);

    coordinator.step().expect("first chunk");
    assert_eq!(
        coordinator.store().cursor(subject).synced_through(),
        Some(coord(100))
    );
    assert_eq!(
        coordinator.store().scan_frontier().expect("frontier"),
        Some(ScanFrontier::new(coord(100), ScanFrontierOrigin::Genesis))
    );
    coordinator.step().expect("next head");
    assert_eq!(
        coordinator.store().cursor(subject).synced_through(),
        Some(coord(110))
    );
    assert_eq!(
        coordinator.store().scan_frontier().expect("frontier"),
        Some(ScanFrontier::new(coord(110), ScanFrontierOrigin::Genesis)),
        "the later scan starts at coverage > 0 but never downgrades the origin"
    );
    assert_eq!(coordinator.adapter().applied, []);
}

/// A stored frontier above the selected head or with a noncanonical
/// hash is explicitly rewound to the newly verified coordinate. Unaffected
/// pools are not resnapshotted by the frontier mismatch alone.
#[test]
fn a_stale_frontier_rewinds_without_resnapshotting_unaffected_pools() {
    let above_head = pool(1);
    let adapter = FakeAdapter::new(&[100]);
    let mut store = FakeStore::seeded(vec![snapshotted(above_head, 90)]);
    store.genesis_claimed = true;
    store.frontier = Some(ScanFrontier::new(coord(120), ScanFrontierOrigin::Windowed));
    let mut above = coordinator(adapter, store, 16, &[above_head]);

    above.step().expect("rewound head");
    assert_eq!(
        above.store().scan_frontier().expect("frontier"),
        Some(ScanFrontier::new(coord(100), ScanFrontierOrigin::Windowed))
    );
    assert_eq!(
        above.store().cursor(above_head).state(),
        PoolSyncState::Ready
    );
    assert!(
        !above.trace().iter().any(|entry| matches!(
            entry,
            CoordinatorTrace::PoolsMarkedResnapshotRequired { .. }
        )),
        "a frontier above head rewinds only the frontier, not canonical pools"
    );

    let bad_hash = pool(2);
    let adapter = FakeAdapter::new(&[120]);
    let mut store = FakeStore::seeded(vec![snapshotted(bad_hash, 100)]);
    store.genesis_claimed = true;
    store.frontier = Some(ScanFrontier::new(
        BlockCoordinate::new(100, B256::repeat_byte(0xEE)),
        ScanFrontierOrigin::Windowed,
    ));
    let mut mismatched = coordinator(adapter, store, 16, &[bad_hash]);

    mismatched.step().expect("hash mismatch rewinds");
    assert_eq!(
        mismatched.store().scan_frontier().expect("frontier"),
        Some(ScanFrontier::new(coord(120), ScanFrontierOrigin::Windowed))
    );
    assert_eq!(
        mismatched.store().cursor(bad_hash).state(),
        PoolSyncState::Ready
    );
    assert!(
        !mismatched.trace().iter().any(|entry| matches!(
            entry,
            CoordinatorTrace::PoolsMarkedResnapshotRequired { .. }
        )),
        "a noncanonical frontier hash rewinds only the frontier"
    );
}

/// A refused unavailable range and an unverified head never advance
/// (or rewrite) the durable frontier.
#[test]
fn unavailable_range_and_unverified_head_leave_the_frontier_unchanged() {
    let stored = ScanFrontier::new(coord(100), ScanFrontierOrigin::Windowed);

    let subject = pool(1);
    let mut adapter = FakeAdapter::new(&[110]);
    adapter.faults.scan_error = Some(AdapterError::EventRangeUnavailable);
    let mut store = FakeStore::seeded(vec![snapshotted(subject, 100)]);
    store.frontier = Some(stored);
    let mut refused = coordinator(adapter, store, 16, &[subject]);
    refused
        .step()
        .expect("unavailable range is a scoped outcome");
    assert_eq!(
        refused.store().scan_frontier().expect("frontier"),
        Some(stored)
    );

    let mut empty_adapter = FakeAdapter::new(&[100]);
    empty_adapter.faults.scan_error = Some(AdapterError::EventRangeUnavailable);
    let mut empty = coordinator(empty_adapter, FakeStore::default(), 16, &[]);
    empty.step().expect("empty unavailable range is scoped");
    assert_eq!(empty.store().scan_frontier().expect("frontier"), None);

    let unverified = pool(2);
    let mut adapter = FakeAdapter::new(&[110]);
    adapter.hash_overrides.insert(110, B256::repeat_byte(0xEE));
    let mut store = FakeStore::seeded(vec![snapshotted(unverified, 100)]);
    store.frontier = Some(stored);
    let mut unverified_run = coordinator(adapter, store, 16, &[unverified]);
    unverified_run.step().expect("unverified head is scoped");
    assert_eq!(
        unverified_run.store().scan_frontier().expect("frontier"),
        Some(stored)
    );
    assert_eq!(
        unverified_run.store().cursor(unverified).synced_through(),
        Some(coord(100)),
        "no scan evidence commits under an unverified head"
    );
}

/// A family apply refusal rolls the frontier back with the chunk's
/// family rows, receipts and coverage.
#[test]
fn a_refused_family_apply_rolls_back_the_frontier_with_the_chunk() {
    let subject = pool(1);
    let stored = ScanFrontier::new(coord(100), ScanFrontierOrigin::Windowed);
    let mut adapter = FakeAdapter::new(&[110]);
    adapter.events = vec![FakeAdapter::event(subject, 105, 1, 9)];
    adapter.faults.apply = true;
    let mut store = FakeStore::seeded(vec![snapshotted(subject, 100)]);
    store.frontier = Some(stored);
    let mut coordinator = coordinator(adapter, store, 16, &[subject]);

    let error = coordinator.step().expect_err("apply refusal surfaces");
    assert!(matches!(error, CoordinatorError::Adapter(_)));
    assert_eq!(
        coordinator.store().scan_frontier().expect("frontier"),
        Some(stored)
    );
    assert_eq!(
        coordinator.store().cursor(subject).synced_through(),
        Some(coord(100))
    );
    assert_eq!(
        coordinator.store().cursor(subject).state(),
        PoolSyncState::CatchingUp
    );
}

#[test]
fn zero_batch_limit_is_refused_at_construction() {
    let result = PoolSyncCoordinator::new(
        FakeAdapter::new(&[100]),
        FakeStore::default(),
        EXCHANGE,
        0,
        &[pool(1)],
    );
    assert!(matches!(result, Err(CoordinatorError::ZeroBatchLimit)));
    drop(result.err());
}

#[test]
#[expect(clippy::field_reassign_with_default)]
fn frontier_anchors_empty_and_live_scans_without_genesis_or_lookback_rescan() {
    // Empty exchange restarting with a durable frontier at head scans from that
    // frontier, not from genesis.
    let mut empty_store = FakeStore::default();
    empty_store.genesis_claimed = true;
    empty_store.frontier = Some(ScanFrontier::new(coord(100), ScanFrontierOrigin::Genesis));
    let adapter = FakeAdapter::new(&[100]);
    let mut empty = coordinator(adapter, empty_store, 16, &[]);
    empty.step().expect("steady empty step");
    assert_eq!(
        empty.adapter().scan_afters,
        vec![100],
        "an empty exchange anchored at the frontier does not rescan genesis"
    );
    assert_eq!(
        empty.store().scan_frontier().expect("frontier"),
        Some(ScanFrontier::new(coord(100), ScanFrontierOrigin::Genesis))
    );

    // A V4-style lookback anchored at a high frontier scans only its bounded
    // lookback window, never genesis, on a fresh/empty coordinator.
    let mut lookback_store = FakeStore::default();
    lookback_store.genesis_claimed = true;
    lookback_store.frontier = Some(ScanFrontier::new(
        coord(100_000),
        ScanFrontierOrigin::Genesis,
    ));
    let mut adapter = FakeAdapter::new(&[100_000]);
    adapter.lookback_blocks = 5_000;
    let mut lookback = coordinator(adapter, lookback_store, 16, &[]);
    lookback.step().expect("bounded lookback step");
    assert_eq!(
        lookback.adapter().scan_afters,
        vec![95_000],
        "a lookback scan anchors at frontier-lookback, not genesis"
    );
}

#[test]
fn mixed_height_catch_up_does_not_regress_a_pool_ahead_of_the_chunk() {
    let (a, b) = (pool(1), pool(2));
    let cursors = vec![
        StoredCursor::new(
            a,
            PoolSyncState::CatchingUp,
            Some(coord(100_000)),
            Some(coord(100_000)),
        ),
        StoredCursor::new(
            b,
            PoolSyncState::CatchingUp,
            Some(coord(300_000)),
            Some(coord(300_000)),
        ),
    ];
    let store = FakeStore::seeded(cursors);
    let adapter = FakeAdapter::new(&[500_000]);
    let mut coordinator = coordinator(adapter, store, 16, &[a, b]);

    let report = coordinator.run_until_complete(12).expect("converges");
    assert!(
        report.is_complete_for(coord(500_000)),
        "mixed-height cohorts converge without CoverageRegression: {:?}",
        report.min_synced_through()
    );
    assert_eq!(
        coordinator.store().cursor(a).synced_through(),
        Some(coord(500_000))
    );
    assert_eq!(
        coordinator.store().cursor(b).synced_through(),
        Some(coord(500_000))
    );
    assert_eq!(coordinator.store().cursor(a).state(), PoolSyncState::Ready);
    assert_eq!(coordinator.store().cursor(b).state(), PoolSyncState::Ready);
}

#[test]
#[expect(clippy::field_reassign_with_default)]
fn windowed_frontier_without_genesis_claim_scans_unscanned_history_from_genesis() {
    let discovered = pool(1);
    let mut store = FakeStore::default();
    store.frontier = Some(ScanFrontier::new(
        coord(100_000),
        ScanFrontierOrigin::Windowed,
    ));
    let mut adapter = FakeAdapter::new(&[100_000, 100_000]);
    adapter.lookback_blocks = 5_000;
    adapter.filter_events_after_block = true;
    adapter.events = vec![FakeAdapter::event(discovered, 80_000, 1, 7).with_discovery(discovered)];
    let mut coordinator = coordinator(adapter, store, 16, &[]);

    coordinator.step().expect("windowed empty step");
    assert_eq!(
        coordinator.adapter().scan_afters,
        vec![0],
        "a Windowed frontier with no durable genesis claim must not skip older discovery history"
    );
    assert!(
        coordinator.trace().iter().any(|entry| matches!(
            entry,
            CoordinatorTrace::PoolDiscovered { subject } if *subject == discovered
        )),
        "the Initialize below the windowed frontier must be discovered: {:?}",
        coordinator.trace()
    );
}

#[test]
#[expect(clippy::field_reassign_with_default)]
fn genesis_frontier_without_durable_claim_rescans_from_genesis_to_repair() {
    let mut store = FakeStore::default();
    store.frontier = Some(ScanFrontier::new(coord(100), ScanFrontierOrigin::Genesis));
    let adapter = FakeAdapter::new(&[100]);
    let mut coordinator = coordinator(adapter, store, 16, &[]);

    coordinator.step().expect("genesis repair scan");
    assert_eq!(
        coordinator.adapter().scan_afters,
        vec![0],
        "a Genesis frontier without the separate durable claim must rescan from genesis"
    );
    assert_eq!(
        coordinator.store().scan_frontier().expect("frontier"),
        Some(ScanFrontier::new(coord(100), ScanFrontierOrigin::Genesis))
    );
}

#[test]
fn live_cursor_without_durable_claim_scans_genesis_for_v2_v3_and_v4() {
    for lookback in [0_u64, 5_000_u64] {
        let subject = pool(1);
        let mut store = FakeStore::seeded(vec![snapshotted(subject, 100_000)]);
        store.frontier = Some(ScanFrontier::new(
            coord(100_000),
            ScanFrontierOrigin::Genesis,
        ));
        let mut adapter = FakeAdapter::new(&[100_000]);
        adapter.lookback_blocks = lookback;
        let mut coordinator = coordinator(adapter, store, 16, &[subject]);

        coordinator.step().expect("live genesis repair scan");
        assert_eq!(
            coordinator.adapter().scan_afters,
            vec![0],
            "a live cursor with no durable claim scans from genesis (lookback {lookback})"
        );
    }
}

#[test]
fn live_cursor_with_windowed_frontier_without_claim_discovers_unscanned_initialize() {
    let (known, discovered) = (pool(1), pool(2));
    let mut store = FakeStore::seeded(vec![snapshotted(known, 100_000)]);
    store.frontier = Some(ScanFrontier::new(
        coord(100_000),
        ScanFrontierOrigin::Windowed,
    ));
    let mut adapter = FakeAdapter::new(&[100_000, 100_000]);
    adapter.lookback_blocks = 5_000;
    adapter.filter_events_after_block = true;
    adapter.events = vec![FakeAdapter::event(discovered, 80_000, 1, 9).with_discovery(discovered)];
    let mut coordinator = coordinator(adapter, store, 16, &[known]);

    coordinator.step().expect("live windowed history scan");
    assert_eq!(
        coordinator.adapter().scan_afters,
        vec![0],
        "a Windowed frontier with a live cursor and no claim must scan earlier history"
    );
    assert!(
        coordinator.trace().iter().any(|entry| matches!(
            entry,
            CoordinatorTrace::PoolDiscovered { subject } if *subject == discovered
        )),
        "the old Initialize below the live cursor/frontier is discovered: {:?}",
        coordinator.trace()
    );
}

#[test]
fn verified_baseline_anchors_at_baseline_minus_lookback_without_genesis_claim() {
    let subject = pool(1);
    let mut adapter = FakeAdapter::new(&[10_400]);
    adapter.lookback_blocks = 5_000;
    let store = FakeStore::seeded(vec![snapshotted(subject, 10_000)])
        .with_verified_baseline(10_000, hash_for(10_000));
    let mut coordinator = coordinator(adapter, store, 16, &[subject]);

    let outcome = coordinator.step().expect("step");

    assert_eq!(
        outcome,
        StepOutcome::CaughtUpOnly {
            head: coord(10_400)
        }
    );
    let scan_afters = &coordinator.adapter().scan_afters;
    assert!(
        scan_afters.iter().all(|after| *after != 0),
        "baseline-anchored scan must never request genesis state logs: {scan_afters:?}"
    );
    assert_eq!(
        scan_afters.first().copied(),
        Some(5_000),
        "live cursors at B select after_block = B - lookback"
    );
    let frontier = coordinator
        .store()
        .scan_frontier()
        .unwrap()
        .expect("frontier written");
    assert_eq!(frontier.coordinate(), coord(10_400));
    assert_eq!(frontier.origin(), ScanFrontierOrigin::Windowed);
    assert!(!coordinator.store().genesis_claimed);
    assert_eq!(coordinator.verified_scanned_from(), Some(5_000));
    assert!(coordinator
        .baseline_covered(Some(coord(10_400)), coord(10_400))
        .unwrap());
    let cursor = coordinator.store().cursor(subject);
    assert_eq!(cursor.state(), PoolSyncState::Ready);
    assert_eq!(cursor.synced_through(), Some(coord(10_400)));
    assert_eq!(cursor.snapshot(), Some(coord(10_000)));
}

#[test]
fn baseline_completed_run_reports_forward_completeness_without_genesis_claim() {
    let subject = pool(1);
    let mut adapter = FakeAdapter::new(&[10_400]);
    adapter.lookback_blocks = 5_000;
    let store = FakeStore::seeded(vec![snapshotted(subject, 10_000)])
        .with_verified_baseline(10_000, hash_for(10_000));
    let coordinator = coordinator(adapter, store, 16, &[subject]);
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let scan_flags = Rc::new(RefCell::new(Vec::new()));
    let flags = Rc::clone(&scan_flags);
    let context = RunContext {
        target: Some(coord(10_400)),
        reported: 1,
        cancel: &cancel,
        candidates: Vec::new(),
        recheck: Box::new(|_| Ok(Vec::new())),
        durable_coverage: Box::new(move |scan_from_genesis| {
            flags.borrow_mut().push(scan_from_genesis);
            Ok(false)
        }),
    };

    let report = drive_assembled(coordinator, context).expect("run");

    assert_eq!(report.stop, RunStop::Complete);
    assert!(report.baseline_covered);
    assert!(!report.discovery_from_genesis);
    assert_eq!(report.legacy_baseline_block, Some(10_000));
    assert_eq!(
        report.legacy_baseline_hash.as_deref(),
        Some(hash_for(10_000).to_string().as_str())
    );
    assert_eq!(
        report.legacy_baseline_source.as_deref(),
        Some("v25_staging")
    );
    assert_eq!(
        report.legacy_baseline_verification.as_deref(),
        Some("verified")
    );
    assert_eq!(
        report.discovery_text(),
        "forward-complete from legacy baseline at block 10000 (not genesis coverage)"
    );
    assert!(
        scan_flags.borrow().iter().all(|flag| !*flag),
        "baseline-anchored run never records a genesis claim: {:?}",
        scan_flags.borrow()
    );
}

#[test]
fn baseline_refusals_and_verification_outcomes_never_anchor_unverified_evidence() {
    let subject = pool(1);
    {
        let mut adapter = FakeAdapter::new(&[10_400]);
        adapter.lookback_blocks = 5_000;
        adapter.hash_overrides.insert(10_000, hash_for(10_001));
        let store = FakeStore::seeded(vec![snapshotted(subject, 10_000)])
            .with_verified_baseline(10_000, hash_for(10_000));
        let mut coordinator = coordinator(adapter, store, 16, &[subject]);
        let err = coordinator.step().expect_err("mismatch refuses");
        assert!(matches!(
            err,
            CoordinatorError::LegacyBaselineInvalidated {
                exchange_id: EXCHANGE,
                block: 10_000
            }
        ));
        assert_eq!(coordinator.store().invalidate_calls, 1);
        let baseline = coordinator.store().legacy.baseline.clone().unwrap();
        assert!(baseline.invalidated());
        assert_eq!(baseline.verification(), CanonicalVerification::Mismatch);
        assert!(coordinator.adapter().scan_afters.is_empty());
        assert!(coordinator.store().frontier.is_none());
        assert!(!coordinator.store().genesis_claimed);
        let cursor = coordinator.store().cursor(subject);
        assert_eq!(cursor.state(), PoolSyncState::CatchingUp);
        assert_eq!(cursor.synced_through(), Some(coord(10_000)));
    }
    for (label, outcome) in [
        ("unavailable", "unavailable"),
        ("wrong_chain", "wrong_chain"),
    ] {
        let mut adapter = FakeAdapter::new(&[10_400]);
        adapter.lookback_blocks = 5_000;
        if label == "unavailable" {
            adapter.canonical_unavailable_at = Some(10_000);
        } else {
            adapter.endpoint_chain_id = Some(999);
        }
        let store = FakeStore::seeded(vec![snapshotted(subject, 10_000)])
            .with_verified_baseline(10_000, hash_for(10_000));
        let mut coordinator = coordinator(adapter, store, 16, &[subject]);
        let err = coordinator.step().expect_err("unverified refuses");
        match err {
            CoordinatorError::LegacyBaselineUnverified {
                exchange_id,
                block,
                outcome: reported,
                ..
            } => {
                assert_eq!(exchange_id, EXCHANGE);
                assert_eq!(block, 10_000);
                assert_eq!(reported, outcome);
            }
            other => panic!("unexpected refusal: {other:?}"),
        }
        assert_eq!(
            coordinator.store().invalidate_calls,
            0,
            "{label} never invalidates"
        );
        let baseline = coordinator.store().legacy.baseline.clone().unwrap();
        assert!(!baseline.invalidated(), "{label} leaves baseline unchanged");
        assert_eq!(baseline.verification(), CanonicalVerification::Verified);
        assert!(coordinator.adapter().scan_afters.is_empty());
        assert!(coordinator.store().frontier.is_none());
        assert!(!coordinator.store().genesis_claimed);
        let cursor = coordinator.store().cursor(subject);
        assert_eq!(cursor.state(), PoolSyncState::CatchingUp);
    }
}

#[test]
fn staged_unadopted_and_invalidated_baselines_refuse_zero_scan() {
    let subject = pool(1);
    {
        let adapter = FakeAdapter::new(&[10_400]);
        let mut store = FakeStore::seeded(vec![snapshotted(subject, 10_000)]);
        store.legacy.adoption_required = true;
        store.legacy.staged_evidence = true;
        let mut coordinator = coordinator(adapter, store, 16, &[subject]);
        let err = coordinator.step().expect_err("staged evidence refuses");
        assert!(matches!(
            err,
            CoordinatorError::LegacyAdoptionRequired {
                exchange_id: EXCHANGE
            }
        ));
        assert!(coordinator.adapter().scan_afters.is_empty());
        assert!(coordinator.adapter().hash_queries.is_empty());
        assert!(coordinator.store().frontier.is_none());
        assert!(!coordinator.store().genesis_claimed);
    }
    {
        let adapter = FakeAdapter::new(&[10_400]);
        let mut store = FakeStore::seeded(vec![snapshotted(subject, 10_000)]);
        store.legacy.baseline = Some(LegacyBaseline::new(
            10_000,
            hash_for(10_000),
            LegacyBaselineSource::V25Staging,
            CanonicalVerification::Mismatch,
            true,
        ));
        let mut coordinator = coordinator(adapter, store, 16, &[subject]);
        let err = coordinator
            .step()
            .expect_err("invalidated baseline refuses");
        assert!(matches!(
            err,
            CoordinatorError::LegacyBaselineInvalidated {
                exchange_id: EXCHANGE,
                block: 10_000
            }
        ));
        assert_eq!(coordinator.store().invalidate_calls, 0);
        assert!(coordinator.adapter().scan_afters.is_empty());
        assert!(coordinator.store().frontier.is_none());
    }
}

#[test]
fn small_baseline_at_or_below_lookback_refuses_anchor_within_lookback() {
    let subject = pool(1);
    let mut adapter = FakeAdapter::new(&[10_400]);
    adapter.lookback_blocks = 5_000;
    let store = FakeStore::seeded(vec![snapshotted(subject, 5_000)])
        .with_verified_baseline(5_000, hash_for(5_000));
    let mut coordinator = coordinator(adapter, store, 16, &[subject]);
    let err = coordinator.step().expect_err("within-lookback refuses");
    assert!(matches!(
        err,
        CoordinatorError::AnchorWithinLookback {
            baseline_block: 5_000,
            lookback: 5_000
        }
    ));
    assert!(coordinator.adapter().scan_afters.is_empty());
    assert_eq!(
        coordinator.adapter().hash_queries,
        vec![5_000],
        "canonical verification runs before the lookback refusal (ADR-119 W4 ordering)"
    );
    assert!(coordinator.store().frontier.is_none());
    assert!(!coordinator.store().genesis_claimed);
}

#[test]
fn live_cursors_below_baseline_or_floor_are_excluded_and_never_lower_scan_to_zero() {
    let admissible = pool(1);
    let below_baseline = pool(2);
    let at_lookback = pool(3);
    let mut adapter = FakeAdapter::new(&[10_400]);
    adapter.lookback_blocks = 5_000;
    adapter.events = vec![FakeAdapter::event(admissible, 10_200, 0, 1)];
    let store = FakeStore::seeded(vec![
        snapshotted(admissible, 10_000),
        snapshotted(below_baseline, 7_000),
        snapshotted(at_lookback, 4_000),
    ])
    .with_verified_baseline(10_000, hash_for(10_000));
    let mut coordinator = coordinator(
        adapter,
        store,
        16,
        &[admissible, below_baseline, at_lookback],
    );

    coordinator.step().expect("step");

    let scan_afters = &coordinator.adapter().scan_afters;
    assert!(
        scan_afters.iter().all(|after| *after != 0),
        "excluded cursors never lower the scan to block 0: {scan_afters:?}"
    );
    assert_eq!(scan_afters.first().copied(), Some(5_000));
    let excluded: Vec<PoolSubject> = coordinator
        .trace()
        .iter()
        .find_map(|entry| match entry {
            CoordinatorTrace::PoolsMarkedResnapshotRequired {
                subjects,
                reason: ResnapshotReason::BaselineFloorExcluded,
            } => Some(subjects.clone()),
            _ => None,
        })
        .expect("baseline-floor exclusions traced");
    assert_eq!(excluded, vec![below_baseline, at_lookback]);
    let cursor = coordinator.store().cursor(admissible);
    assert_eq!(cursor.state(), PoolSyncState::Ready);
    assert_eq!(cursor.synced_through(), Some(coord(10_400)));
    assert_eq!(coordinator.adapter().applied.len(), 1);
    assert!(coordinator
        .baseline_covered(Some(coord(10_400)), coord(10_400))
        .unwrap());
}

#[test]
fn refused_scan_makes_baseline_covered_report_incomplete() {
    let subject = pool(1);
    let mut adapter = FakeAdapter::new(&[10_400]);
    adapter.lookback_blocks = 5_000;
    adapter.faults.scan_error = Some(AdapterError::EventRangeUnavailable);
    let store = FakeStore::seeded(vec![snapshotted(subject, 10_000)])
        .with_verified_baseline(10_000, hash_for(10_000));
    let coordinator = coordinator(adapter, store, 16, &[subject]);
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let context = RunContext {
        target: Some(coord(10_400)),
        reported: 1,
        cancel: &cancel,
        candidates: Vec::new(),
        recheck: Box::new(|_| Ok(Vec::new())),
        durable_coverage: Box::new(|_| Ok(false)),
    };

    let report = drive_assembled(coordinator, context).expect("run reports");

    assert!(
        matches!(
            report.stop,
            RunStop::DiscoveryIncomplete {
                range_unavailable: true,
                ..
            }
        ),
        "a refused scan reports DiscoveryIncomplete, never false Complete: {:?}",
        report.stop
    );
    assert!(!report.baseline_covered);
    assert!(!report.is_complete());
    assert!(!report.discovery_text().starts_with("forward-complete"));
}
