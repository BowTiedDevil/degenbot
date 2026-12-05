//! Transaction intent for the coordination substrate: every write window here
//! reads before it writes, so it is opened with the lock it will need.
//!
//! Every chunk, recovery, startup, preparation, and registry write proves a claim
//! and then writes inside ONE transaction. In WAL a `DEFERRED` transaction takes
//! its read snapshot at the first read and only then asks to upgrade to the
//! database write lock. When another writer has committed in between, SQLite
//! refuses the upgrade with `SQLITE_BUSY_SNAPSHOT`; when a competing writer holds
//! the lock, the upgrade is refused with `SQLITE_BUSY` outright, because waiting
//! would hold the read lock that writer needs. Neither refusal consults
//! `busy_timeout`, and the two writers need not share a scope: markets are
//! unrelated rows in one database file, so two independent markets are exactly
//! the pair that races. `IMMEDIATE` takes the write lock at `BEGIN`, so a competing
//! window waits on `busy_timeout` and the claim a window proves is still the claim
//! it writes against.
//!
//! Read windows are the other side of the same intent and stay `DEFERRED`: the
//! bot's held read (`degenbot_db::HeldRead`) takes one snapshot at startup and
//! every read inside it sees that same cut, with no write lock taken.
//!
//! `tests::independent_market_writers_commit_concurrently` is the cross-process
//! regression: two real processes, one market each, running this window in rounds.
//! `tests::a_held_chunk_commit_does_not_kill_a_sibling_writer` is its contention
//! sibling: one process holds a chunk commit's write lock past the pre-fix
//! `busy_timeout` budget while the other commits its own windows, so the budget
//! that absorbs a sibling's chunk commit ([`crate::pragma::BUSY_TIMEOUT_MS`]) is
//! pinned at the seam that fails without it.

use rusqlite::{Connection, Transaction, TransactionBehavior};

/// Open a write window: the database write lock is taken now, so the reads a
/// caller proves before writing cannot be refused for a stale snapshot.
pub(crate) fn write(connection: &mut Connection) -> rusqlite::Result<Transaction<'_>> {
    connection.transaction_with_behavior(TransactionBehavior::Immediate)
}

#[cfg(test)]
mod tests;
