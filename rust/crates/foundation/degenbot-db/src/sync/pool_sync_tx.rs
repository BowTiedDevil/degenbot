//! One transaction's worth of pool-sync authority (ADR-119 D2/D3/D9).
//!
//! The store's standalone doors each commit what they write, which is right for
//! a read or a single transition and wrong for the two commits the sync loop
//! actually makes: a snapshot batch (family rows + cursor coordinates) and a
//! catch-up chunk (family event effects + receipts + coverage). Both must land
//! or neither (ADR-119 D2 atomic visibility, D9 retry-the-batch-only).
//!
//! [`PoolSyncTransaction`] is that unit of work. It wraps the caller's own
//! transaction, so the family writes an adapter issues through
//! [`PoolSyncTransaction::connection`] and the pool-sync writes issued through
//! its methods share one commit point. Nothing here opens, commits, or rolls
//! back a transaction itself: [`crate::pool_updater::PoolUpdaterDb::pool_sync_transaction`]
//! owns that, so a caller cannot hold a handle past the transaction's life.

use rusqlite::Connection;

use crate::sync::pool_continuous::PoolSubject;
use crate::sync::pool_sync::{
    self, BlockCoordinate, EventPosition, PoolSyncCursor, PoolSyncError, PoolSyncReport,
    ReceiptVerdict,
};

/// The pool-sync capability scoped to one open transaction.
///
/// Every method delegates to the same body its standalone door uses, so the
/// refusals and the state machine are identical; only the commit boundary
/// differs.
#[derive(Debug)]
pub struct PoolSyncTransaction<'conn> {
    connection: &'conn Connection,
    exchange_id: i64,
}

impl<'conn> PoolSyncTransaction<'conn> {
    pub(crate) const fn new(connection: &'conn Connection, exchange_id: i64) -> Self {
        Self {
            connection,
            exchange_id,
        }
    }

    /// The exchange this transaction is scoped to.
    #[must_use]
    pub const fn exchange_id(&self) -> i64 {
        self.exchange_id
    }

    /// The transaction's own connection: the surface an adapter's family
    /// writes compose through, so a family row and the cursor that certifies it
    /// are one commit.
    #[must_use]
    pub const fn connection(&self) -> &'conn Connection {
        self.connection
    }

    /// Register pools as `Discovered` (idempotent).
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for a subject this exchange does not own.
    pub fn register(&self, subjects: &[PoolSubject]) -> Result<u64, PoolSyncError> {
        pool_sync::register_on(self.connection, self.exchange_id, subjects)
    }

    /// Record that this exchange's discovery scan began at genesis. The write
    /// participates in the caller's transaction, so a fenced coordinator can
    /// reconcile its held projection fence before and after this UPDATE and
    /// commit only when both checks pass.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError::Db`] when the exchange row is missing or the update
    /// fails.
    pub fn mark_exchange_discovered_from_genesis(
        &self,
        chain_id: i64,
    ) -> Result<(), PoolSyncError> {
        crate::discovery_coverage::mark_covered_on_conn(
            self.connection,
            chain_id,
            self.exchange_id,
        )?;
        Ok(())
    }

    /// One pool's cursor, or `None` when no row registers it.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] when the stored row does not decode.
    pub fn cursor(&self, subject: PoolSubject) -> Result<Option<PoolSyncCursor>, PoolSyncError> {
        pool_sync::cursor_on(self.connection, subject)
    }

    /// Every stored cursor for the exchange.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] when a stored row does not decode.
    pub fn all_cursors(&self) -> Result<Vec<PoolSyncCursor>, PoolSyncError> {
        pool_sync::all_cursors_on(self.connection, self.exchange_id)
    }

    /// The next bounded snapshot batch.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for a zero limit or a decode failure.
    pub fn pending_batch(&self, limit: usize) -> Result<Vec<PoolSubject>, PoolSyncError> {
        pool_sync::pending_batch_on(self.connection, self.exchange_id, limit)
    }

    /// Move a batch into `Snapshotting`.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for the refused subject.
    pub fn begin_snapshot(&self, subjects: &[PoolSubject]) -> Result<u64, PoolSyncError> {
        pool_sync::begin_snapshot_on(self.connection, self.exchange_id, subjects)
    }

    /// Commit one snapshot batch at `pin` (also drops receipts the pin covers).
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for the refused subject.
    pub fn commit_snapshot(
        &self,
        pin: BlockCoordinate,
        subjects: &[PoolSubject],
    ) -> Result<u64, PoolSyncError> {
        pool_sync::commit_snapshot_on(self.connection, self.exchange_id, pin, subjects)
    }

    /// Advance synced-through coverage to `through`.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for a regression, conflict, or uncommitted subject.
    pub fn advance_coverage(
        &self,
        subjects: &[PoolSubject],
        through: BlockCoordinate,
        target: BlockCoordinate,
    ) -> Result<u64, PoolSyncError> {
        pool_sync::advance_coverage_on(self.connection, self.exchange_id, subjects, through, target)
    }

    /// Mark pools `ResnapshotRequired`.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for a `Discovered` subject.
    pub fn mark_resnapshot_required(&self, subjects: &[PoolSubject]) -> Result<u64, PoolSyncError> {
        pool_sync::mark_resnapshot_on(self.connection, self.exchange_id, subjects)
    }

    /// Record durable receipts for applied events.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for an unknown or unregistered subject.
    pub fn record_receipts(
        &self,
        subject: PoolSubject,
        positions: &[EventPosition],
    ) -> Result<u64, PoolSyncError> {
        pool_sync::record_receipts_on(self.connection, self.exchange_id, subject, positions)
    }

    /// The receipts at or before `through` for one pool.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] when a stored position does not decode.
    pub fn receipts(
        &self,
        subject: PoolSubject,
        through: BlockCoordinate,
    ) -> Result<Vec<EventPosition>, PoolSyncError> {
        pool_sync::receipts_on(self.connection, self.exchange_id, subject, through)
    }

    /// Classify `position` against this pool's durable receipts, given the
    /// `synced_through` coordinate its cursor reports (ADR-119 D4, bounded).
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for an unknown subject or the underlying failure.
    pub fn receipt_verdict(
        &self,
        subject: PoolSubject,
        position: EventPosition,
        synced_through: BlockCoordinate,
    ) -> Result<ReceiptVerdict, PoolSyncError> {
        pool_sync::receipt_verdict_on(
            self.connection,
            self.exchange_id,
            subject,
            position,
            synced_through,
        )
    }

    /// The derived report for the exchange.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] on a decode or underlying failure.
    pub fn report(&self) -> Result<PoolSyncReport, PoolSyncError> {
        pool_sync::report_on(self.connection, self.exchange_id)
    }
}
