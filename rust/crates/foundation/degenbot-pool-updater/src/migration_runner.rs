//! The production migration entry: the adapter that puts the updater's
//! `MigrationSink` port on the database's cursor store, and the runner that calls
//! `plan` then `apply` against a real exchange.
//!
//! The policy (what a row means, which recovery is cheaper, when to refuse) lives
//! in [`crate::migration`]; this module only moves it across the seam, so the fast
//! policy suite and the production path share one classifier.

use alloy::primitives::B256;
use degenbot_db::pool_updater::PoolUpdaterDb;
use degenbot_db::sync::pool_sync::PoolSyncState;
use degenbot_db::sync::pool_sync_migration::{
    MigrationCursor, MigrationSubject, PoolSyncMigrationStore, ScanControl,
};
use degenbot_db::sync::BlockCoordinate;

use crate::migration::{
    apply, plan, ApplyReport, CursorWrite, LegacyRow, MigrationError, MigrationPlan, MigrationSink,
    Pin, RecoveryChoice, Subject,
};

/// The database's cursor store, seen through the migration's port.
///
/// `CursorWrite.exchange_id` is taken from the row and handed to the store, which
/// independently refuses a cursor whose exchange disagrees with its own binding.
/// Both layers exist on purpose: the policy refuses a foreign plan before the
/// first write, and the store refuses a foreign row that reaches it anyway.
#[derive(Debug)]
pub struct PoolSyncMigrationAdapter<'db, 'fence> {
    store: PoolSyncMigrationStore<'db>,
    exchange_id: i64,
    target: usize,
    now_ms: i64,
    fence: &'fence degenbot_db::sync::ProjectionWriterGuard,
}

impl<'db, 'fence> PoolSyncMigrationAdapter<'db, 'fence> {
    #[must_use]
    pub const fn new(
        db: &'db PoolUpdaterDb<'db>,
        exchange_id: i64,
        target: usize,
        now_ms: i64,
        fence: &'fence degenbot_db::sync::ProjectionWriterGuard,
    ) -> Self {
        Self {
            store: PoolSyncMigrationStore::new(db, exchange_id),
            exchange_id,
            target,
            now_ms,
            fence,
        }
    }
}

const fn to_subject(subject: Subject) -> MigrationSubject {
    match subject {
        Subject::Pool(id) => MigrationSubject::Pool(id),
        Subject::ManagedPool(id) => MigrationSubject::ManagedPool(id),
    }
}

const fn from_subject(subject: MigrationSubject) -> Subject {
    match subject {
        MigrationSubject::Pool(id) => Subject::Pool(id),
        MigrationSubject::ManagedPool(id) => Subject::ManagedPool(id),
    }
}

fn to_coordinate(pin: &Pin) -> Result<BlockCoordinate, String> {
    let hash = pin
        .hash
        .parse::<B256>()
        .map_err(|_| format!("pin at {} is not a block hash", pin.block))?;
    Ok(BlockCoordinate::new(pin.block, hash))
}

fn from_coordinate(coordinate: &BlockCoordinate) -> Pin {
    Pin {
        block: coordinate.block_number(),
        hash: format!("{:#x}", coordinate.block_hash()),
    }
}

fn to_state(word: &str) -> Result<PoolSyncState, String> {
    match word {
        "pending" => Ok(PoolSyncState::Pending),
        "snapshotting" => Ok(PoolSyncState::Snapshotting),
        "catching_up" => Ok(PoolSyncState::CatchingUp),
        "ready" => Ok(PoolSyncState::Ready),
        "resnapshot_required" => Ok(PoolSyncState::ResnapshotRequired),
        other => Err(format!("state word {other:?} is not a cursor state")),
    }
}

impl MigrationSink for PoolSyncMigrationAdapter<'_, '_> {
    fn exchange(&self) -> i64 {
        self.exchange_id
    }

    fn cursor(&self, subject: Subject) -> Result<Option<CursorWrite>, MigrationError> {
        let stored =
            self.store
                .cursor(to_subject(subject))
                .map_err(|error| MigrationError::CursorRead {
                    subject,
                    detail: error.to_string(),
                })?;
        let Some(stored) = stored else {
            return Ok(None);
        };
        Ok(Some(CursorWrite {
            subject: from_subject(stored.subject),
            exchange_id: stored.exchange_id,
            state: String::from(stored.state.as_str()),
            snapshot: stored.snapshot.as_ref().map(from_coordinate),
            synced_through: stored.synced_through.as_ref().map(from_coordinate),
        }))
    }

    fn write_cursor(&mut self, cursor: &CursorWrite) -> Result<(), String> {
        let stored = MigrationCursor {
            exchange_id: cursor.exchange_id,
            subject: to_subject(cursor.subject),
            state: to_state(&cursor.state)?,
            snapshot: cursor.snapshot.as_ref().map(to_coordinate).transpose()?,
            synced_through: cursor
                .synced_through
                .as_ref()
                .map(to_coordinate)
                .transpose()?,
        };
        self.store
            .write_cursor(self.fence, &stored)
            .map_err(|error| error.to_string())
    }

    fn checkpoint(&mut self, completed: usize) -> Result<(), String> {
        self.store
            .checkpoint(completed, self.target, self.now_ms)
            .map_err(|error| error.to_string())
    }
}

/// The production migration entry for one exchange.
#[derive(Debug)]
pub struct MigrationRunner<'db> {
    db: &'db PoolUpdaterDb<'db>,
    exchange_id: i64,
    target: u64,
    resnapshot_unit_blocks: u64,
}

impl<'db> MigrationRunner<'db> {
    #[must_use]
    pub const fn new(
        db: &'db PoolUpdaterDb<'db>,
        exchange_id: i64,
        target: u64,
        resnapshot_unit_blocks: u64,
    ) -> Self {
        Self {
            db,
            exchange_id,
            target,
            resnapshot_unit_blocks,
        }
    }

    /// The exchange this runner migrates.
    #[must_use]
    pub const fn exchange_id(&self) -> i64 {
        self.exchange_id
    }

    /// Stream the exchange's legacy rows and classify them. **Writes nothing.**
    ///
    /// # Known limit: the plan is fully materialised
    ///
    /// The plan holds one entry per legacy row (two owned hash strings each), so an
    /// exchange the size of the stopped Base V4 bootstrap — 3,598,504 managed pools —
    /// keeps a resident plan for the duration of the run. This is a limit, not a TODO:
    /// the reader streams, but the classification cannot, and the paged
    /// classify/apply with page-boundary checkpoints is the shape that would remove it.
    ///
    /// The plan accounts for every subject the reader delivers, and `rows` is
    /// BORROWED, not dropped, when `plan()` builds it: the streamed rows and the plan
    /// are both live at peak, so peak memory is the page's worth of rows PLUS the plan,
    /// not the plan alone.
    ///
    /// # Errors
    ///
    /// [`MigrationError::Ambiguous`] and [`MigrationError::TargetBelowEvidence`]
    /// from the policy, and [`MigrationError::Sink`] when the scan itself fails.
    pub fn refuse_legacy_adoption(&self) -> Result<(), MigrationError> {
        let store = PoolSyncMigrationStore::new(self.db, self.exchange_id);
        match store.legacy_adoption_refusal() {
            Ok(Some(refusal)) => Err(MigrationError::LegacyAdoptionState {
                exchange: refusal.exchange,
                reason: refusal.reason,
            }),
            Ok(None) => Ok(()),
            Err(error) => Err(MigrationError::Sink(error.to_string())),
        }
    }

    #[expect(clippy::missing_errors_doc)]
    pub fn dry_run(&self) -> Result<MigrationPlan, MigrationError> {
        self.refuse_legacy_adoption()?;
        let store = PoolSyncMigrationStore::new(self.db, self.exchange_id);
        let mut rows = Vec::new();
        store
            .for_each_legacy_row(|row| {
                rows.push(LegacyRow {
                    subject: from_subject(row.subject),
                    exchange_id: row.exchange_id,
                    state: row.state,
                    snapshot: row.snapshot.as_ref().map(from_coordinate),
                    synced_through: row.synced_through.as_ref().map(from_coordinate),
                });
                Ok(ScanControl::Continue)
            })
            .map_err(|error| MigrationError::Sink(error.to_string()))?;
        plan(self.target, self.resnapshot_unit_blocks, &rows)
    }

    /// Apply a plan under one recovery choice.
    ///
    /// `budget` bounds how many writes this pass makes, so a cancelled or
    /// interrupted pass stops at a checkpoint the next pass resumes from.
    ///
    /// # Errors
    ///
    /// [`MigrationError::ExchangeMismatch`] when the plan holds another exchange's
    /// rows, and [`MigrationError::Sink`] when the store refuses a write.
    /// `guard` is REQUIRED and is held by the caller across this call: the migration is
    /// a projection writer, so an unfenced write does not compile. The dry path takes
    /// no guard because it takes no write at all.
    ///
    /// # Known limit: per-row transactions
    ///
    /// Each cursor write is its own transaction, each followed by a checkpoint, so a
    /// full run over the stopped Base V4 bootstrap (3,598,504 managed pools) issues
    /// roughly 7.2 M transactions in one invocation. Paged apply with page-boundary
    /// checkpoints is the shape that removes this; until then `budget` is what bounds a
    /// single invocation. Named as a limit, not a TODO.
    pub fn run(
        &self,
        plan: &MigrationPlan,
        choice: RecoveryChoice,
        budget: Option<usize>,
        now_ms: i64,
        guard: &degenbot_db::sync::ProjectionWriterGuard,
    ) -> Result<ApplyReport, MigrationError> {
        self.refuse_legacy_adoption()?;
        let mut adapter = PoolSyncMigrationAdapter::new(
            self.db,
            self.exchange_id,
            plan.rows.len(),
            now_ms,
            guard,
        );
        match budget {
            None => apply(plan, choice, &mut adapter),
            Some(budget) => apply(
                plan,
                choice,
                &mut BudgetedSink {
                    inner: adapter,
                    remaining: budget,
                },
            ),
        }
    }
}

/// A sink that stops accepting writes after a budget, which is how a cancelled or
/// interrupted pass ends at a checkpoint instead of finishing.
struct BudgetedSink<S> {
    inner: S,
    remaining: usize,
}

impl<S: MigrationSink> MigrationSink for BudgetedSink<S> {
    fn exchange(&self) -> i64 {
        self.inner.exchange()
    }

    fn cursor(&self, subject: Subject) -> Result<Option<CursorWrite>, MigrationError> {
        self.inner.cursor(subject)
    }

    fn write_cursor(&mut self, cursor: &CursorWrite) -> Result<(), String> {
        if self.remaining == 0 {
            return Err(String::from("the pass budget is exhausted"));
        }
        self.remaining -= 1;
        self.inner.write_cursor(cursor)
    }

    fn checkpoint(&mut self, completed: usize) -> Result<(), String> {
        self.inner.checkpoint(completed)
    }
}
