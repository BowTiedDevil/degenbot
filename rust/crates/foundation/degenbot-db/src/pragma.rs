//! The concurrency PRAGMA prefix every open path asserts before the schema step,
//! hardened against a concurrent fresh-open.
//!
//! The sequence is `busy_timeout` at [`BUSY_TIMEOUT_MS`],
//! `synchronous=NORMAL`, then `journal_mode=WAL`. WAL is file-persistent;
//! `busy_timeout`/`synchronous` are per-connection.
//!
//! # Why `busy_timeout` is the whole cross-writer discipline
//!
//! Every write window opens `BEGIN IMMEDIATE` ([`crate::sync::tx::write`]): the
//! database write lock is taken at `BEGIN`, so no window upgrades a read
//! snapshot and none reads a claim it then writes against stale. What serializes
//! two runs — two families, or two markets — is therefore `SQLite`'s own
//! file-level write lock, and the only thing that absorbs the wait is this
//! connection's `busy_timeout`: a window that finds the lock held sleeps on the
//! busy handler instead of failing.
//!
//! The budget must outlast the longest legitimate peer window, and that is a
//! catch-up chunk commit — one transaction carrying a whole chunk's relational
//! apply, its frames, deltas, checkpoint, cursors, and registry mirror. The
//! contention ladder in `docs/updater-durability-measurements.md` ("Write-window
//! budget"): a sibling window against a held write lock fails at the budget to
//! the millisecond (5.004 s against a 5 s budget), while a peer's steady-state
//! windows hold the lock 13-88 ms. A budget shorter than a chunk commit
//! therefore kills the sibling mid-chunk in both directions — the pool's chunk
//! commit killed the Aave run, and the Aave's per-block writes killed the pool
//! run (card X7GVPD). 30 s covers a whole catch-up chunk and stays two orders of
//! magnitude above the steady state; `sync::tx`'s
//! `a_held_chunk_commit_does_not_kill_a_sibling_writer` pins it.
//!
//! A database-wide writer latch is the other shape the seam could take, and it is
//! the wrong one: disjoint projections commit concurrently by design (two
//! markets, two families), and a latch would serialize them while moving the wait
//! rather than shortening the hold it waits for. `BEGIN IMMEDIATE` plus this
//! budget leaves concurrent writers concurrent and makes an overlapping pair
//! wait.
//!
//! The budget is also the worst-case delay of a write window: a run stopping
//! while a sibling commits a chunk waits at most the budget before its terminal
//! record lands. A window that still exhausts it surfaces `SQLITE_BUSY`
//! (`database is locked`), which the run records as
//! `StopReason::AnchorUnavailable` (`Retryable`), so supervision restarts it.
//!
//! # Why `journal_mode=WAL` needs its own retry
//!
//! Converting a fresh, `journal_mode=DELETE` file to WAL takes a brief
//! EXCLUSIVE lock. SQLite does **not** invoke the connection's busy handler for
//! the journal-mode switch, so a second opener converting the *same* fresh file
//! at the same moment gets `SQLITE_BUSY`/`SQLITE_LOCKED` immediately — no
//! matter how large `busy_timeout` is. That is the one fresh-open step the
//! busy timeout cannot absorb, and it is why two processes racing
//! `db_upgrade_database` / `DegenbotDb::open` on a fresh path could still fail
//! even after the DDL became idempotent (`CREATE ... IF NOT EXISTS`): the loser
//! died in the PRAGMA prefix with `database is locked` before it ever reached
//! the schema step.
//!
//! The fix is a bounded retry on the WAL switch alone, under the workspace's
//! canonical `RetryPolicy`. It is safe because once ANY opener has switched
//! the file to WAL the pragma becomes a lock-free no-op that returns `"wal"`;
//! the retry only ever spins while a peer holds the conversion lock, and it is
//! capped so a genuinely stuck lock still surfaces as an error instead of
//! hanging the open forever.

use degenbot_core::retry::RetryPolicy;
use rusqlite::Connection;

use crate::error::DbError;

/// The wait every opened connection grants a competing writer before `SQLite`
/// reports `SQLITE_BUSY` ([`apply_open_pragmas`]).
///
/// Sized to the longest legitimate peer write window — a catch-up chunk commit
/// (see the module docs) — because this budget is the one absorption point
/// between two updater runs on one file. A window held past it is a real
/// refusal, not a tuning miss: the run records `database is locked` as a
/// retryable stop.
pub(crate) const BUSY_TIMEOUT_MS: u64 = 30_000;

/// Bounded backoff for the WAL-activation retry: up to 12 attempts, base 5 ms
/// doubling to a 400 ms cap (~2.2 s total). Only ever consumed while a peer
/// holds the fresh-file WAL-conversion lock, so a generous budget costs nothing
/// on the uncontended steady-state reopen (attempt 1 succeeds immediately).
const WAL_RETRY: RetryPolicy = RetryPolicy {
    max_attempts: 12,
    base_delay: 0.005,
    max_delay: 0.4,
    jitter: 0.0,
};

/// Apply the concurrency PRAGMA prefix every open path asserts before the schema
/// step: `busy_timeout` + `synchronous` (per-connection) then
/// `journal_mode=WAL` (file-persistent), with the WAL switch retried through
/// transient fresh-open contention (see the module docs).
///
/// # Errors
///
/// [`DbError::Sqlite`] on a non-contention PRAGMA failure, or when the WAL
/// switch stays contended past the retry budget.
pub(crate) fn apply_open_pragmas(conn: &Connection) -> Result<(), DbError> {
    // `busy_timeout` first: it covers every later statement on this connection
    // (the schema DDL included), and it is what makes the DDL batch itself
    // serialize cleanly between two fresh openers.
    conn.execute_batch(&format!(
        "PRAGMA busy_timeout={BUSY_TIMEOUT_MS};\nPRAGMA synchronous=NORMAL;"
    ))?;
    enable_wal(conn)
}

/// Switch this connection's file to WAL, retrying the switch through the
/// busy-handler-suppressed fresh-open contention (see the module docs).
fn enable_wal(conn: &Connection) -> Result<(), DbError> {
    let mut attempt: u32 = 1;
    loop {
        match conn.query_row("PRAGMA journal_mode=WAL;", [], |row| {
            row.get::<_, String>(0)
        }) {
            Ok(_) => return Ok(()),
            Err(error) if is_busy_locked(&error) && attempt < WAL_RETRY.max_attempts => {
                std::thread::sleep(WAL_RETRY.capped_backoff(attempt));
                attempt += 1;
            }
            Err(error) => return Err(DbError::Sqlite(error)),
        }
    }
}

/// Whether a `SQLite` failure is the busy/locked contention a retry may clear.
/// A busy handler reports an EXTENDED code; the primary code is the low byte.
fn is_busy_locked(error: &rusqlite::Error) -> bool {
    let rusqlite::Error::SqliteFailure(failure, _) = error else {
        return false;
    };
    let primary = failure.extended_code & 0xFF;
    primary == rusqlite::ffi::SQLITE_BUSY || primary == rusqlite::ffi::SQLITE_LOCKED
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "tests assert on known-valid inputs")]
mod tests {
    use super::*;

    #[test]
    fn apply_open_pragmas_sets_the_concurrency_trio_on_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pragmas.db");
        let conn = Connection::open(&path).unwrap();
        apply_open_pragmas(&conn).unwrap();

        let journal: String = conn
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(journal.to_ascii_lowercase(), "wal");
        let busy: i64 = conn
            .query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
            .unwrap();
        let declared = match crate::integer_column::integer_column(BUSY_TIMEOUT_MS) {
            Ok(declared) => declared,
            Err(e) => unreachable!("the busy timeout fits an INTEGER column: {e:?}"),
        };
        assert_eq!(
            busy, declared,
            "the connection grants a competing writer the declared write-window budget"
        );
        let sync: i64 = conn
            .query_row("PRAGMA synchronous;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 1); // NORMAL == 1
    }

    #[test]
    fn apply_open_pragmas_is_idempotent_and_tolerant_of_memory() {
        // A second application on an already-WAL file is a no-op.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("twice.db");
        let conn = Connection::open(&path).unwrap();
        apply_open_pragmas(&conn).unwrap();
        apply_open_pragmas(&conn).unwrap();
        let journal: String = conn
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(journal.to_ascii_lowercase(), "wal");

        // `:memory:` reports "memory" (SQLite has no WAL for it) and must not
        // error — the open path tolerates both.
        let mem = Connection::open_in_memory().unwrap();
        apply_open_pragmas(&mem).unwrap();
    }

    #[test]
    fn is_busy_locked_matches_busy_and_locked_only() {
        let busy = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(5), None);
        let locked = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(6), None);
        let constraint = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(19), None);
        assert!(is_busy_locked(&busy));
        assert!(is_busy_locked(&locked));
        assert!(!is_busy_locked(&constraint));
    }
}
