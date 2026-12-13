//! The family-write seam a pool-sync adapter composes inside one transaction
//! (ADR-119 D2/D9).
//!
//! [`super::PoolSyncTransaction`] owns a family's writes only through
//! [`super::PoolSyncTransaction::connection`]: the family primitives below take
//! the caller's own `&Connection`, so an adapter's family row and the cursor or
//! receipt that certifies it share ONE commit point.
//!
//! # Why these are free functions and not handle methods
//!
//! Every `PoolUpdaterDb` method takes the handle's `parking_lot::Mutex` for its
//! whole window, and that mutex is not reentrant: calling a handle method from
//! inside a `pool_sync_transaction` closure would re-lock the connection the
//! transaction already holds and deadlock. These bodies take the connection the
//! closure already owns instead, which is why a snapshot batch
//! (pools + liquidity rows + cursor) and a catch-up chunk (event effect +
//! receipt + coverage) can each be one transaction.
//!
//! # Sequencing they do not change
//!
//! Snapshot *reads* are RPC and must run outside any write transaction, so the
//! coordinator's `begin_snapshot` stays a standalone earlier transaction and the
//! crash window between it and this persist is covered by stale-`Snapshotting`
//! recovery, which the durable cursor enumeration supplies.

use hashbrown::HashMap;

use degenbot_math::concentrated_liquidity::liquidity_mapping::LiquidityAtTick;
use rusqlite::Connection;

use crate::connection::DegenbotDb;
use crate::discovery::{V2PoolRowInput, V3PoolRowInput, V4PoolRowInput};
use crate::error::DbError;
use crate::liquidity_updater::LiquidityWriteSet;
use crate::BlockLog;

/// Upsert a batch of V2 pool rows (plus their token rows) on `conn`.
///
/// # Errors
///
/// [`DbError`] when `kind` is not a V2 family, or on any write failure.
pub fn upsert_v2_pools(
    conn: &Connection,
    chain: i64,
    kind: &str,
    exchange_id: i64,
    fee_denominator: i64,
    rows: &[V2PoolRowInput],
) -> Result<(), DbError> {
    DegenbotDb::upsert_v2_pools_on_conn(conn, chain, kind, exchange_id, fee_denominator, rows)
}

/// Upsert a batch of V3 pool rows on `conn`.
///
/// # Errors
///
/// [`DbError`] when `kind` is not a V3 family, or on any write failure.
pub fn upsert_v3_pools(
    conn: &Connection,
    chain: i64,
    kind: &str,
    exchange_id: i64,
    fee_denominator: i64,
    rows: &[V3PoolRowInput],
) -> Result<(), DbError> {
    DegenbotDb::upsert_v3_pools_on_conn(conn, chain, kind, exchange_id, fee_denominator, rows)
}

/// Upsert a batch of V4 managed-pool rows on `conn`, returning the
/// `managed_pools` ids in row order.
///
/// # Errors
///
/// [`DbError`] when the manager address is unknown for `chain`, or on any write
/// failure.
pub fn upsert_v4_pools(
    conn: &Connection,
    chain: i64,
    manager_address: &str,
    fee_denominator: i64,
    rows: &[V4PoolRowInput],
) -> Result<Vec<i64>, DbError> {
    DegenbotDb::upsert_v4_pools_on_conn(conn, chain, manager_address, fee_denominator, rows)
}

/// Replace a V3 pool's committed liquidity map on `conn`: delete the rows the
/// snapshot omits, upsert the live ones, and stamp the last-event marker.
///
/// This is the pinned snapshot write for the V3 families — one call, one
/// transaction, so the map and the cursor that certifies it cannot separate.
///
/// # Errors
///
/// [`DbError`] on any delete, upsert, or stamp failure.
pub fn replace_v3_liquidity_map(
    conn: &Connection,
    pool_id: i64,
    tick_data: &HashMap<i32, LiquidityAtTick>,
    marker: BlockLog,
) -> Result<(), DbError> {
    let live: Vec<i32> = tick_data.keys().copied().collect();
    DegenbotDb::delete_stale_v3_positions_on_conn(conn, pool_id, &live)?;
    DegenbotDb::upsert_v3_liquidity_positions_on_conn(conn, pool_id, tick_data)?;
    DegenbotDb::set_v3_liquidity_update_marker_on_conn(
        conn,
        pool_id,
        marker.block,
        marker.log_index,
    )?;
    Ok(())
}

/// Replace a V4 managed pool's committed liquidity map on `conn` (the V4 twin
/// of [`replace_v3_liquidity_map`]).
///
/// # Errors
///
/// [`DbError`] on any delete, upsert, or stamp failure.
pub fn replace_v4_liquidity_map(
    conn: &Connection,
    managed_pool_id: i64,
    tick_data: &HashMap<i32, LiquidityAtTick>,
    marker: BlockLog,
) -> Result<(), DbError> {
    let live: Vec<i32> = tick_data.keys().copied().collect();
    DegenbotDb::delete_stale_v4_positions_on_conn(conn, managed_pool_id, &live)?;
    DegenbotDb::upsert_v4_liquidity_positions_on_conn(conn, managed_pool_id, tick_data)?;
    DegenbotDb::set_v4_liquidity_update_marker_on_conn(
        conn,
        managed_pool_id,
        marker.block,
        marker.log_index,
    )?;
    Ok(())
}

/// Apply one decoded V3 event's liquidity delta on `conn` (the family effect a
/// catch-up chunk commits beside its receipt and coverage advance).
///
/// A write set with no `last_event` is refused before anything is written: the
/// same marker-free hole the `replace_*_liquidity_map` doors close at the type
/// level is reachable here through a hand-built [`LiquidityWriteSet`], so the
/// seam refuses it rather than writing a map the fold's fence cannot see.
///
/// # Errors
///
/// [`DbError::UnfencedLiquidityWrite`] when the write set states no marker, and
/// [`DbError`] on any delete, upsert, or stamp failure.
pub fn apply_v3_liquidity_delta(
    conn: &Connection,
    delta: &LiquidityWriteSet,
) -> Result<(), DbError> {
    // The refusal lives in the shared delta body this seam and the chunk
    // writer both reach, so exactly one place enforces it.
    DegenbotDb::persist_v3_liquidity_delta_on_conn(conn, delta)
}

/// Apply one decoded V4 event's liquidity delta on `conn`.
///
/// Refuses a marker-free write set for the same reason as
/// [`apply_v3_liquidity_delta`]: the V4 event fold's fence compares the marker,
/// so a delta that moves the map without stamping it is exactly the stale-base
/// loss the fence exists to prevent.
///
/// # Errors
///
/// [`DbError::UnfencedLiquidityWrite`] when the write set states no marker, and
/// [`DbError`] on any delete, upsert, or stamp failure.
pub fn apply_v4_liquidity_delta(
    conn: &Connection,
    delta: &LiquidityWriteSet,
) -> Result<(), DbError> {
    // See [`apply_v3_liquidity_delta`]: one enforcement point, in the shared body.
    DegenbotDb::persist_v4_liquidity_delta_on_conn(conn, delta)
}
