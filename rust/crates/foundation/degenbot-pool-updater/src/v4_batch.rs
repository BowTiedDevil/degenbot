//! A V4 batch's family writes, composed into the coordinator's one
//! transaction (ADR-119 D2/D9).
//!
//! The coordinator sequences a batch; the family supplies the rows. These
//! helpers are the join between the two: they take the connection the
//! store's atomic door hands the adapter and issue the V4 writes on it, so
//! a managed pool's liquidity map and the sync cursor that certifies it
//! are one commit. They deliberately take a plain [`Connection`] rather
//! than a `PoolUpdaterDb` handle: re-entering the handle inside the
//! coordinator's transaction would take the same non-reentrant lock the
//! transaction holds and deadlock.
//!
//! Absence of a connection is a refusal, not a silent skip: a store with
//! no `SQLite` handle (an in-memory fake) cannot persist family rows, and a
//! real V4 batch that believed it had committed would be lying about the
//! rows a cursor then names.

use degenbot_db::sync::pool_sync_family;
use degenbot_db::{ApplyLiquidityAtTick, BlockLog, DbError, LiquidityWriteSet};
use hashbrown::HashMap;
use rusqlite::Connection;

use crate::coordinator::AdapterError;

/// One managed pool's pinned V4 snapshot: the complete initialized-tick
/// map read at one block, plus the family marker the map is stamped with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V4SnapshotWrite {
    managed_pool_id: i64,
    tick_data: HashMap<i32, ApplyLiquidityAtTick>,
    marker: BlockLog,
}

impl V4SnapshotWrite {
    /// The snapshot of `managed_pool_id` at `marker`'s position.
    ///
    /// The marker is required, not optional: a replacement that stamps no marker
    /// leaves the family rows changed while the pool's liquidity marker still
    /// names the older position, which is invisible to the event fold's fence
    /// (the apply compares that marker through the transaction connection). A
    /// marker-free replacement is therefore unrepresentable from this seam —
    /// the database door it feeds takes the marker by value for the same
    /// reason.
    ///
    /// # Examples
    ///
    /// A marker is not optional:
    ///
    /// ```compile_fail
    /// use degenbot_pool_updater::V4SnapshotWrite;
    /// use hashbrown::HashMap;
    ///
    /// let _ = V4SnapshotWrite::new(1, HashMap::new(), None);
    /// ```
    #[must_use]
    pub const fn new(
        managed_pool_id: i64,
        tick_data: HashMap<i32, ApplyLiquidityAtTick>,
        marker: BlockLog,
    ) -> Self {
        Self {
            managed_pool_id,
            tick_data,
            marker,
        }
    }

    /// The `managed_pools.id` this snapshot belongs to.
    #[must_use]
    pub const fn managed_pool_id(&self) -> i64 {
        self.managed_pool_id
    }

    /// The complete initialized-tick map the pin read returned.
    #[must_use]
    pub const fn tick_data(&self) -> &HashMap<i32, ApplyLiquidityAtTick> {
        &self.tick_data
    }

    /// The family marker the map is stamped with (the snapshot pin).
    #[must_use]
    pub const fn marker(&self) -> BlockLog {
        self.marker
    }
}

/// The connection a family write must use, or the refusal that says why
/// a batch cannot be persisted.
fn require<'conn>(
    family: Option<&'conn Connection>,
    what: &str,
) -> Result<&'conn Connection, AdapterError> {
    family.ok_or_else(|| {
        AdapterError::Other(format!(
            "{what} needs the coordinator transaction's connection; this store has none"
        ))
    })
}

fn family_error(error: &DbError) -> AdapterError {
    AdapterError::Other(format!("family write refused: {error}"))
}

/// Replace one managed pool's committed V4 liquidity map on the
/// coordinator's transaction connection: the ticks the pin omits are
/// deleted, the live ones upserted, and the marker stamped, all inside
/// the caller's transaction.
///
/// # Errors
///
/// [`AdapterError`] when no family connection was handed down or the
/// write refuses; the caller's transaction rolls the batch back.
pub fn persist_v4_snapshot(
    write: &V4SnapshotWrite,
    family: Option<&Connection>,
) -> Result<(), AdapterError> {
    let connection = require(family, "a V4 snapshot write")?;
    pool_sync_family::replace_v4_liquidity_map(
        connection,
        write.managed_pool_id(),
        write.tick_data(),
        write.marker(),
    )
    .map_err(|error| family_error(&error))
}

/// Apply one decoded V4 event's liquidity delta on the coordinator's
/// transaction connection, beside the receipt that records it.
///
/// The write set's own marker is what the fold's fence compares, so the family
/// door refuses a write set that states none (the same marker-free hole the
/// snapshot door closes at the type level).
///
/// # Errors
///
/// [`AdapterError`] when no family connection was handed down or the
/// write refuses; the caller's transaction rolls the effect and its
/// receipt back together.
pub fn apply_v4_delta(
    delta: &LiquidityWriteSet,
    family: Option<&Connection>,
) -> Result<(), AdapterError> {
    let connection = require(family, "a V4 event apply")?;
    pool_sync_family::apply_v4_liquidity_delta(connection, delta)
        .map_err(|error| family_error(&error))
}
