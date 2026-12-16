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

use hashbrown::HashMap;
use rusqlite::Connection;

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::sync::pool_continuous::PoolSubject;
use crate::sync::pool_sync::{
    self, BlockCoordinate, EventPosition, PoolSyncCursor, PoolSyncError, PoolSyncReport,
    ReceiptVerdict,
};
use crate::BlockLog;
use degenbot_math::concentrated_liquidity::liquidity_mapping::LiquidityAtTick;

/// Read a V3 pool's committed tick map on a transaction connection (ADR-119
/// W7). The body is the existing on-connection reader, promoted here so the
/// coordinator fold can read one pool's base map while its writer-fenced
/// transaction is open without re-entering the store handle's mutex.
///
/// # Errors
///
/// [`DbError`] on a decode or SQLite failure.
pub fn v3_liquidity_map_on_conn(
    connection: &Connection,
    pool_id: i64,
    block: u64,
) -> Result<HashMap<i32, LiquidityAtTick>, DbError> {
    DegenbotDb::fetch_v3_liquidity_map_on_conn(connection, pool_id, block)
}

/// Read a V4 managed pool's committed tick map on a transaction connection.
///
/// # Errors
///
/// [`DbError`] on a decode or SQLite failure.
pub fn v4_liquidity_map_on_conn(
    connection: &Connection,
    managed_pool_id: i64,
    block: u64,
) -> Result<HashMap<i32, LiquidityAtTick>, DbError> {
    DegenbotDb::fetch_v4_liquidity_map_on_conn(connection, managed_pool_id, block)
}

/// Read a V3 pool's committed liquidity-update marker on a transaction
/// connection (ADR-119 W7 fence re-read).
///
/// # Errors
///
/// [`DbError`] on a decode or SQLite failure.
pub fn v3_liquidity_marker_on_conn(
    connection: &Connection,
    pool_id: i64,
) -> Result<Option<BlockLog>, DbError> {
    DegenbotDb::fetch_v3_liquidity_marker_on_conn(connection, pool_id)
}

/// Read a V4 managed pool's committed liquidity-update marker on a
/// transaction connection.
///
/// # Errors
///
/// [`DbError`] on a decode or SQLite failure.
pub fn v4_liquidity_marker_on_conn(
    connection: &Connection,
    managed_pool_id: i64,
) -> Result<Option<BlockLog>, DbError> {
    DegenbotDb::fetch_v4_liquidity_marker_on_conn(connection, managed_pool_id)
}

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

    /// The committed V3 tick map for `pool_id`, read on this transaction's
    /// connection (ADR-119 W7).
    ///
    /// # Errors
    ///
    /// [`DbError`] on a decode or SQLite failure.
    pub fn v3_liquidity_map(
        &self,
        pool_id: i64,
        block: u64,
    ) -> Result<HashMap<i32, LiquidityAtTick>, DbError> {
        v3_liquidity_map_on_conn(self.connection, pool_id, block)
    }

    /// The committed V4 tick map for `managed_pool_id`, read on this
    /// transaction's connection.
    ///
    /// # Errors
    ///
    /// [`DbError`] on a decode or SQLite failure.
    pub fn v4_liquidity_map(
        &self,
        managed_pool_id: i64,
        block: u64,
    ) -> Result<HashMap<i32, LiquidityAtTick>, DbError> {
        v4_liquidity_map_on_conn(self.connection, managed_pool_id, block)
    }

    /// The V3 family marker, read on this transaction's connection.
    ///
    /// # Errors
    ///
    /// [`DbError`] on a decode or SQLite failure.
    pub fn v3_liquidity_marker(&self, pool_id: i64) -> Result<Option<BlockLog>, DbError> {
        v3_liquidity_marker_on_conn(self.connection, pool_id)
    }

    /// The V4 family marker, read on this transaction's connection.
    ///
    /// # Errors
    ///
    /// [`DbError`] on a decode or SQLite failure.
    pub fn v4_liquidity_marker(&self, managed_pool_id: i64) -> Result<Option<BlockLog>, DbError> {
        v4_liquidity_marker_on_conn(self.connection, managed_pool_id)
    }

    /// Record baseline-provenance membership for subjects adopted under the
    /// exchange's verified legacy baseline on this transaction's connection.
    ///
    /// # Errors
    ///
    /// [`DbError`] for a missing/non-verified baseline or an unregistered or
    /// foreign subject; nothing is written on refusal.
    pub fn record_legacy_baseline_subjects(
        &self,
        chain_id: i64,
        subjects: &[(crate::discovery_coverage::LegacySubjectKind, i64)],
    ) -> Result<(), DbError> {
        crate::discovery_coverage::record_legacy_baseline_subjects_on_conn(
            self.connection,
            chain_id,
            self.exchange_id,
            subjects,
        )
    }

    /// Read the exchange's baseline-provenance membership on this
    /// transaction's connection.
    ///
    /// # Errors
    ///
    /// [`DbError`] for an absent/wrong-chain exchange or a decode failure.
    pub fn legacy_baseline_subjects(
        &self,
        chain_id: i64,
    ) -> Result<Vec<(crate::discovery_coverage::LegacySubjectKind, i64)>, DbError> {
        crate::discovery_coverage::legacy_baseline_subjects_on_conn(
            self.connection,
            chain_id,
            self.exchange_id,
        )
    }

    /// Register pools as `Pending` (idempotent).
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
    /// [`PoolSyncError`] for a `Pending` subject.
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

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use alloy::primitives::{Address, B256, U128};
    use degenbot_math::concentrated_liquidity::liquidity_mapping::LiquidityAtTick;
    use rusqlite::params;
    use tempfile::TempDir;

    use crate::fixture::FixtureDb;
    use crate::pool_updater::PoolUpdaterDb;
    use crate::sync::pool_sync_family;
    use crate::BlockLog;

    #[test]
    #[expect(clippy::too_many_lines)]
    fn transaction_connection_map_and_marker_doors_read_inside_the_txn() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("pool-sync-tx-doors.db");
        let exchange_id = {
            let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
            let exchange = fixture
                .upsert_exchange(1, "uniswap_v3", Address::repeat_byte(0xf1), None)
                .unwrap();
            let conn = fixture.lock();
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
                 VALUES (1, 1, ?1, 'T0', 'T0', 18), (2, 1, ?2, 'T1', 'T1', 18)",
                params![
                    Address::repeat_byte(0x01).to_checksum(None),
                    Address::repeat_byte(0x02).to_checksum(None)
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (1, ?1, 1, 'uniswap_v3', 1, 2, ?2)",
                params![Address::repeat_byte(0xaa).to_checksum(None), exchange.id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO uniswap_v3_pools (pool_id, tick_spacing, fee_token0, fee_token1, \
                 fee_denominator) VALUES (1, 60, 3000, 3000, 1000000)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
                 VALUES (1, ?1, 1, 'uniswap_v4', ?2)",
                params![Address::repeat_byte(0xcc).to_checksum(None), exchange.id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO managed_pools (id, kind, manager_id) VALUES (1, 'uniswap_v4', 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, \
                 currency0_id, currency1_id, fee_currency0, fee_currency1, \
                 fee_denominator, tick_spacing) \
                 VALUES (1, ?1, ?2, 1, 2, 3000, 3000, 1000000, 60)",
                params![
                    B256::repeat_byte(0x44).to_string(),
                    Address::ZERO.to_checksum(None)
                ],
            )
            .unwrap();
            exchange.id
        };
        let (updater, _state) = PoolUpdaterDb::open(&path).unwrap();
        let mut v3_ticks = HashMap::new();
        v3_ticks.insert(
            60,
            LiquidityAtTick {
                liquidity_net: 5_i128,
                liquidity_gross: U128::from(5_u64),
                block: 90,
            },
        );
        let mut v4_ticks = HashMap::new();
        v4_ticks.insert(
            120,
            LiquidityAtTick {
                liquidity_net: -7_i128,
                liquidity_gross: U128::from(7_u64),
                block: 90,
            },
        );
        updater
            .pool_sync_transaction::<(), crate::sync::PoolSyncError>(exchange_id, |tx| {
                pool_sync_family::replace_v3_liquidity_map(
                    tx.connection(),
                    1,
                    &v3_ticks,
                    BlockLog {
                        block: 91,
                        log_index: 2,
                    },
                )?;
                pool_sync_family::replace_v4_liquidity_map(
                    tx.connection(),
                    1,
                    &v4_ticks,
                    BlockLog {
                        block: 92,
                        log_index: 3,
                    },
                )?;
                Ok(())
            })
            .unwrap();
        let (v3_map, v4_map, v3_marker, v4_marker) = updater
            .pool_sync_transaction::<_, crate::sync::PoolSyncError>(exchange_id, |tx| {
                let v3_map = tx.v3_liquidity_map(1, 90)?;
                let v4_map = tx.v4_liquidity_map(1, 90)?;
                let v3_marker = tx.v3_liquidity_marker(1)?;
                let v4_marker = tx.v4_liquidity_marker(1)?;
                Ok((v3_map, v4_map, v3_marker, v4_marker))
            })
            .unwrap();
        assert_eq!(v3_map.get(&60).map(|tick| tick.liquidity_net), Some(5));
        assert_eq!(v4_map.get(&120).map(|tick| tick.liquidity_net), Some(-7));
        assert_eq!(
            v3_marker,
            Some(BlockLog {
                block: 91,
                log_index: 2
            })
        );
        assert_eq!(
            v4_marker,
            Some(BlockLog {
                block: 92,
                log_index: 3
            })
        );
    }
}
