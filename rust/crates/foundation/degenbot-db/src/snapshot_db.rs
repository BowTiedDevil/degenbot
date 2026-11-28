//! [`SnapshotDb`] — a held read-transaction handle over one `SQLite` connection.
//!
//! `SQLite` WAL is MVCC: a read transaction sees the database as of when its
//! first read started, and concurrent writer commits (the `pool_updater`
//! process, on its own connection) do not perturb the reader's view. The
//! "freeze the DB cut at bot startup + hand it out across `build_paths`"
//! guarantee is therefore a primitive `SQLite` already provides — the bot just
//! has to read inside one transaction.
//!
//! [`SnapshotDb`] wraps ONE `Mutex<Connection>` with `BEGIN` issued at
//! [`SnapshotDb::open`] + `COMMIT` at [`SnapshotDb::commit`] (or implicit
//! rollback on drop — harmless for a read-only tx). Every `fetch_*` call
//! re-locks the `Mutex` and runs its `SELECT` on the SAME connection —
//! re-entering the open transaction. No `rusqlite::Transaction<'_>` object is
//! stored (that would be a self-referential borrow against the
//! `MutexGuard`); the transaction state lives on the `Connection` in `SQLite`.
//!
//! Behavior test: `tests/wal_snapshot_isolation.rs` confirms a held deferred
//! read tx freezes the view across concurrent writer commits + releases on
//! commit.
//!
//! This is the RAW held-transaction handle: its `fetch_*` doors answer the
//! unaggregated shapes and its `TickMapDb` impl is the assembler-facing seam.
//! A consumer that needs coherent typed values — and a holder lifecycle the
//! close can actually drain — uses `crate::held_read::HeldRead` instead.
//!
//! Owned (not borrowing): a consumer stores an `Arc<SnapshotDb>` alongside its
//! own handle — no self-referential lifetime. `Send + Sync` via the `Mutex`.

use std::path::Path;

use parking_lot::Mutex;
use rusqlite::Connection;

use crate::discovery_read::{fetch_discovery_rows_on_conn, DiscoveryPoolRow};
use crate::error::DbError;
use crate::migrate::{ensure_schema_at_open, SchemaState};
use crate::pragma::apply_open_pragmas;
use crate::read::{fetch_newest_update_block_on_conn, ExchangeFamily};
use crate::snapshot::{
    fetch_liquidity_map_on_conn, fetch_liquidity_map_v4_on_conn,
    fetch_liquidity_update_block_on_conn, fetch_liquidity_update_block_v4_on_conn, LiquidityMap,
    TickMapDb,
};
use alloy::primitives::{Address, B256};

/// A read-only DB handle with an open deferred read transaction held for the
/// lifetime of the handle. Every `fetch_*` call runs inside that one
/// transaction, so all reads share a single DB snapshot frozen at the first
/// read — immune to concurrent writer commits.
///
/// `query_only=on` is set after `ensure_schema` (mirrors `DegenbotDb::open`),
/// so the held tx stays a read tx — it can't accidentally upgrade and take a
/// write lock.
///
/// Drop semantics: dropping without [`Self::commit`] ends the transaction
/// (rollback — harmless for a read-only tx, releases the WAL snapshot). Call
/// [`Self::commit`] explicitly to release the snapshot early (e.g. at the end
/// of `build_paths`) so the WAL can checkpoint.
pub struct SnapshotDb {
    conn: Mutex<Connection>,
}

impl SnapshotDb {
    /// Open a file-backed `SnapshotDb`: PRAGMAs + [`ensure_schema`] +
    /// `query_only=on` + `BEGIN` (deferred). The snapshot is established at
    /// the first `fetch_*` read inside.
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a connection/PRAGMA/DDL failure,
    /// [`DbError::UnrecognizedSchema`] for unrecognized files.
    pub fn open(path: &Path) -> Result<(Self, SchemaState), DbError> {
        Self::open_with(path)
    }

    /// Open an in-memory `SnapshotDb` (for tests). Same open sequence +
    /// `BEGIN` as [`Self::open`].
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a connection/PRAGMA/DDL failure.
    pub fn open_in_memory() -> Result<(Self, SchemaState), DbError> {
        Self::open_with(Path::new(":memory:"))
    }

    /// Wrap [`Self::finish_open`] in the handle.
    fn open_with(path: &Path) -> Result<(Self, SchemaState), DbError> {
        let (conn, state) = Self::finish_open(path)?;
        Ok((
            Self {
                conn: Mutex::new(conn),
            },
            state,
        ))
    }

    /// A raw connection to `path` (`:memory:` supported) with the three
    /// concurrency PRAGMAs already applied — the connection factory
    /// [`ensure_schema_at_open`] takes, used for the initial open and (only on
    /// a heal, which this handle never requests) the post-heal reopen.
    fn open_primed(path: &Path) -> Result<Connection, DbError> {
        let conn = if path == Path::new(":memory:") {
            Connection::open_in_memory()?
        } else {
            Connection::open(path)?
        };
        // The shared helper (mirrors `DegenbotDb`) retries the fresh-file WAL
        // switch, which SQLite's busy handler does NOT cover.
        apply_open_pragmas(&conn)?;
        Ok(conn)
    }

    /// PRAGMAs + the schema gate + `query_only=on` + `BEGIN` — the one held
    /// read open both this raw handle and [`crate::held_read::HeldRead`] use.
    fn finish_open(path: &Path) -> Result<(Connection, SchemaState), DbError> {
        open_held_connection(path)
    }

    /// Commit the held read transaction + consume the handle. Releases the
    /// WAL snapshot so the updater's checkpoint can reclaim `-wal` space.
    /// After this, the `SnapshotDb` is unusable (consumed).
    ///
    /// # Errors
    /// [`DbError::Sqlite`] if the `COMMIT` fails.
    pub fn commit(self) -> Result<(), DbError> {
        let conn = self.conn.into_inner();
        conn.execute_batch("COMMIT;")?;
        Ok(())
    }

    /// Read every candidate pool for `chain_id` inside the held deferred read
    /// transaction — the `build_paths.py` discovery enumeration over ONE
    /// frozen DB cut (see [`crate::discovery_read`]).
    ///
    /// # Errors
    /// Same error conditions as [`crate::discovery_read::fetch_discovery_rows_on_conn`].
    pub fn fetch_discovery_rows(&self, chain_id: i64) -> Result<Vec<DiscoveryPoolRow>, DbError> {
        let conn = self.lock();
        fetch_discovery_rows_on_conn(&conn, chain_id)
    }

    /// Lock the underlying connection (for the `_on_conn` free functions).
    fn lock(&self) -> parking_lot::MutexGuard<'_, Connection> {
        self.conn.lock()
    }
}

/// A connection to `path` with the open PRAGMAs applied, the schema gate run
/// (never healing), `query_only=on` set, and one deferred read transaction
/// begun — the shared open for both raw held-tx handles ([`SnapshotDb`]) and the
/// typed [`crate::held_read::HeldRead`].
///
/// # Errors
///
/// [`DbError::Sqlite`] on a connection/PRAGMA/DDL failure and
/// [`DbError::UnrecognizedSchema`] for an unrecognized file.
pub(crate) fn open_held_connection(path: &Path) -> Result<(Connection, SchemaState), DbError> {
    let (conn, state) = ensure_schema_at_open(path, false, SnapshotDb::open_primed)?;
    conn.pragma_update(None, "query_only", "on")?;
    // `query_only=on` blocks INSERT/UPDATE/DELETE but NOT transaction control
    // (BEGIN/COMMIT) — verified by `tests/wal_snapshot_isolation.rs`. The
    // snapshot is established at the first SELECT inside (deferred behavior).
    conn.execute_batch("BEGIN;")?;
    match state {
        SchemaState::Unrecognized => Err(DbError::UnrecognizedSchema),
        other => Ok((conn, other)),
    }
}

impl TickMapDb for SnapshotDb {
    fn fetch_liquidity_map(&self, pool_address: Address) -> Result<Option<LiquidityMap>, DbError> {
        let conn = self.lock();
        fetch_liquidity_map_on_conn(&conn, pool_address)
    }
    fn fetch_liquidity_map_v4(
        &self,
        pool_manager: Address,
        pool_id_hash: B256,
    ) -> Result<Option<LiquidityMap>, DbError> {
        let conn = self.lock();
        fetch_liquidity_map_v4_on_conn(&conn, pool_manager, pool_id_hash)
    }
    fn fetch_newest_update_block(
        &self,
        chain: i64,
        family: ExchangeFamily,
    ) -> Result<Option<i64>, DbError> {
        let conn = self.lock();
        fetch_newest_update_block_on_conn(&conn, chain, family)
    }
    fn fetch_liquidity_update_block(&self, pool_address: Address) -> Result<Option<i64>, DbError> {
        let conn = self.lock();
        fetch_liquidity_update_block_on_conn(&conn, pool_address)
    }
    fn fetch_liquidity_update_block_v4(
        &self,
        pool_manager: Address,
        pool_id_hash: B256,
    ) -> Result<Option<i64>, DbError> {
        let conn = self.lock();
        fetch_liquidity_update_block_v4_on_conn(&conn, pool_manager, pool_id_hash)
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A held `SnapshotDb` sees a frozen DB view: a write to the underlying
    /// file (via a separate writer connection) after the first read does not
    /// perturb `fetch_*` results read through the held tx. This is the
    /// behavior `tests/wal_snapshot_isolation.rs` confirms at the raw
    /// `rusqlite` level; here it's confirmed through the `SnapshotDb` API
    /// (the surface `assemble_*_tick_map`'s Db arm reads through).
    #[test]
    fn snapshot_db_freezes_view_across_concurrent_writer() {
        let dir = tempfile::TempDir::new().expect("tmpdir");
        let db_path: PathBuf = dir.path().join("snap.sqlite");

        // Seed via a write-capable connection (mirrors the updater writing
        // rows before the bot starts). `open_for_writes` runs `ensure_schema`
        // (creates the tables); inserts use `foreign_keys=OFF` to avoid the
        // token FK (the seed is a synthetic fixture, not a real pool).
        {
            let (w, _) = crate::connection::DegenbotDb::open_for_writes(&db_path).unwrap();
            let conn = w.lock();
            conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
            conn.execute_batch(
                "INSERT OR IGNORE INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
                 VALUES (0, 1, '0x0', 'T', 'T', 18);\
                 INSERT OR IGNORE INTO exchanges (id, chain_id, name, active, last_update_block, factory) \
                 VALUES (1, 1, 'uniswap_v3', 1, 100, '0x1F98431c8aD98523631AE4a59f267346ea31F984');\
                 INSERT OR IGNORE INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (10, '0xPool', 1, 'uniswap_v3', 0, 0, 1);\
                 INSERT OR IGNORE INTO liquidity_positions (id, pool_id, tick, liquidity_net, liquidity_gross) \
                 VALUES (1, 10, -100, '1000', '1000');",
            )
            .unwrap();
        }

        // Open the SnapshotDb (held tx begins).
        let (snap, _) = SnapshotDb::open(&db_path).expect("open snapshot db");

        // First read establishes the snapshot at block 100.
        let s1 = snap
            .fetch_newest_update_block(1, ExchangeFamily::V3)
            .unwrap();
        assert_eq!(s1, Some(100));

        // Concurrent writer advances the exchange to block 110.
        {
            let w = Connection::open(&db_path).unwrap();
            w.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")
                .unwrap();
            w.execute(
                "UPDATE exchanges SET last_update_block = 110 WHERE id = 1",
                [],
            )
            .unwrap();
        }

        // The held tx STILL sees block 100 — the writer's commit is invisible.
        let s2 = snap
            .fetch_newest_update_block(1, ExchangeFamily::V3)
            .unwrap();
        assert_eq!(s2, Some(100), "held SnapshotDb tx freezes the view");

        // Commit releases the snapshot.
        snap.commit().unwrap();

        // After commit, a fresh SnapshotDb sees the writer's 110.
        let (snap2, _) = SnapshotDb::open(&db_path).unwrap();
        let s3 = snap2
            .fetch_newest_update_block(1, ExchangeFamily::V3)
            .unwrap();
        assert_eq!(s3, Some(110), "fresh tx after commit sees the live DB");
    }
}
