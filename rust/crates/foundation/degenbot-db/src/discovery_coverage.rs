//! The exchange's durable discovery-coverage record: whether that exchange's
//! discovery scan ever began at genesis.
//!
//! ADR-120 P2 makes "the store is caught up" a reachable verdict only when the
//! discovery window is known to cover the creation history. That is a
//! HISTORICAL fact about one exchange, and it has to outlive the process that
//! learned it: a run resuming an exchange an earlier process discovered must
//! still answer it, or a fully synchronized database can never report complete.
//! A scan start held in memory cannot state it — it is reborn empty with every
//! adapter — so the fact is stored on the `exchanges` row it is about.
//!
//! # The column
//!
//! `exchanges.discovered_from_genesis` is nullable and admits only `1`. Both
//! halves carry meaning:
//!
//! - **nullable** — a row that has never recorded a genesis-anchored scan claims
//!   nothing, which is this schema's spelling of unknown beside it (the same
//!   distinction `exchanges.cursor_origin` draws). Absence reads as "not
//!   covered", so an upgraded file keeps the refusal it already had instead of
//!   inheriting a claim no scan ever made.
//! - **only `1`** — coverage of the creation history is historical: once a scan
//!   began at genesis the creation history stays covered, and a later windowed
//!   scan cannot un-cover it. A stored `0` would be a durable lie the predicate
//!   would have to distrust, so the CHECK refuses it.
//!
//! The claim is retired — set back to absent — by a pool exchange reset, whose
//! purge removes the rows the claim was about (the writer substrate's cold-boot
//! rewind). Left standing, it would let the exchange's next run report complete
//! over an empty registry: the eagerness ADR-120 P1 forbids.
//!
//! # The column is not `cursor_origin`
//!
//! `cursor_origin` is a LABEL (`cold_boot`, `forward`, `continuous`) for the resume
//! claim's completeness, not a coordinate and not a coverage statement.
//! Overloading it would make every reader of the cursor pair also mean "discovery
//! covered genesis", and would give the reset's rewind two unrelated jobs.
//!
//! # Where the doors are
//!
//! Both doors are on the run's own handle — see
//! [`crate::pool_updater::PoolUpdaterDb::mark_exchange_discovered_from_genesis`]
//! and [`crate::pool_updater::PoolUpdaterDb::exchange_discovered_from_genesis`]
//! — and delegate to the `_on_conn` primitives here, so one SQL statement
//! states the fact. [`apply_step`] is schema v21's migration body.

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::DbError;

/// The `exchanges` column that states the fact, named once so the migration's
/// guard, the doors, and any consumer's own read agree on the spelling.
pub const DISCOVERY_COVERAGE_COLUMN: &str = "discovered_from_genesis";

/// The column definition the schema head states and the v21 step appends. One
/// text, so a column added to an existing file and a column created by the head
/// are the same column with the same CHECK.
const COLUMN_DEF: &str = "discovered_from_genesis BOOLEAN \
     CHECK (discovered_from_genesis IS NULL OR discovered_from_genesis = 1)";

/// Record that `exchange_id`'s discovery scan began at genesis.
///
/// The write states the positive fact only: the column admits nothing else, and
/// the record is historical, so recording it twice states the same history.
///
/// # Errors
///
/// [`DbError::MissingRow`] when no row of `chain_id` carries `exchange_id`: a
/// record that reached no row would leave the coverage predicate false forever
/// with nothing in the database naming what broke.
pub(crate) fn mark_covered_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<(), DbError> {
    let written = conn.execute(
        "UPDATE exchanges SET discovered_from_genesis = 1 WHERE chain_id = ?1 AND id = ?2",
        params![chain_id, exchange_id],
    )?;
    if written == 0 {
        return Err(DbError::MissingRow(format!(
            "exchanges id={exchange_id} chain={chain_id} (discovery coverage record)"
        )));
    }
    Ok(())
}

/// Whether `exchange_id`'s discovery has ever begun at genesis — the durable
/// answer to ADR-120's coverage question.
///
/// A row that never recorded the fact reads `false`; the absence of the ROW is a
/// different answer, because the caller's decision ("may this run complete?")
/// must name the real breakage instead of reporting an exchange that is not
/// there as one that claims nothing.
///
/// # Errors
///
/// [`DbError::MissingRow`] when no row of `chain_id` carries `exchange_id`.
pub(crate) fn covers_genesis_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<bool, DbError> {
    let stored: Option<Option<bool>> = conn
        .query_row(
            "SELECT discovered_from_genesis FROM exchanges WHERE chain_id = ?1 AND id = ?2",
            params![chain_id, exchange_id],
            |row| row.get(0),
        )
        .optional()?;
    let stored = stored.ok_or_else(|| {
        DbError::MissingRow(format!(
            "exchanges id={exchange_id} chain={chain_id} (discovery coverage read)"
        ))
    })?;
    Ok(stored == Some(true))
}

/// Apply schema v21 inside the caller's transaction: add the coverage column
/// where it is absent.
///
/// The guard is why this body is code rather than a DDL batch: `SQLite` has no
/// `ADD COLUMN IF NOT EXISTS`, and a file whose baseline step already replayed
/// the current head carries the column already — the same file the release
/// matrix stamps behind the binary to prove a forward upgrade. Skipping keeps
/// such a file's `exchanges` DDL the head's own, and a genuine pre-v21 file gains
/// the column with its rows, ids, and checks untouched.
///
/// # Errors
///
/// The step's `SQLite` failure; the caller rolls the step's transaction back and
/// states this in its failure context.
pub(crate) fn apply_step(conn: &Connection) -> Result<(), rusqlite::Error> {
    if !has_column(conn, DISCOVERY_COVERAGE_COLUMN)? {
        conn.execute_batch(&format!("ALTER TABLE exchanges ADD COLUMN {COLUMN_DEF};"))?;
    }
    Ok(())
}

/// Whether `exchanges` already declares `column`.
fn has_column(conn: &Connection, column: &str) -> Result<bool, rusqlite::Error> {
    let mut statement = conn.prepare("PRAGMA table_info(exchanges)")?;
    let names = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(names.iter().any(|name| name == column))
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The `exchanges` shape the v20 head stated: no coverage column.
    const EXCHANGES_V20: &str = "\
CREATE TABLE exchanges (
\tid INTEGER NOT NULL,
\tchain_id INTEGER NOT NULL,
\tname TEXT NOT NULL,
\tactive BOOLEAN NOT NULL,
\tlast_update_block INTEGER,
\tfactory VARCHAR(42) NOT NULL,
\tdeployer VARCHAR(42),
\tcursor_origin TEXT CHECK (cursor_origin IS NULL OR cursor_origin IN ('cold_boot', 'forward', 'continuous')),
\tlast_update_block_hash VARCHAR(66) CHECK (last_update_block_hash IS NULL OR (substr(last_update_block_hash, 1, 2) = '0x' AND length(last_update_block_hash) = 66)),
\tPRIMARY KEY (id)
);";

    /// A v20 file carrying one exchange whose cursor states real progress.
    fn v20(conn: &Connection) {
        conn.execute_batch(EXCHANGES_V20).unwrap();
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, \
             factory, cursor_origin) VALUES (7, 1, 'uniswap_v3', 1, 6100, '0xf1', 'forward')",
            [],
        )
        .unwrap();
    }

    fn column_names(conn: &Connection) -> Vec<String> {
        let mut statement = conn.prepare("PRAGMA table_info(exchanges)").unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// A file that predates the column gains it, and every row it holds is
    /// untouched — the claim itself is absent, because no scan ever made one.
    #[test]
    fn the_step_adds_the_column_and_preserves_every_row() {
        let conn = Connection::open_in_memory().unwrap();
        v20(&conn);
        assert!(!column_names(&conn)
            .iter()
            .any(|name| name == DISCOVERY_COVERAGE_COLUMN));

        apply_step(&conn).unwrap();

        assert!(column_names(&conn)
            .iter()
            .any(|name| name == DISCOVERY_COVERAGE_COLUMN));
        let preserved: (i64, i64, String) = conn
            .query_row(
                "SELECT last_update_block, active, cursor_origin FROM exchanges WHERE id = 7",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(preserved, (6_100, 1, "forward".to_string()));
        assert!(
            !covers_genesis_on_conn(&conn, 1, 7).unwrap(),
            "an added column claims nothing"
        );
    }

    /// A file whose baseline step already replayed the head carries the column:
    /// the step writes nothing, and the stored DDL stays the head's own.
    #[test]
    fn the_step_leaves_a_head_shaped_file_byte_identical() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::schema::SCHEMA_HEAD).unwrap();
        let before: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'exchanges'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        apply_step(&conn).unwrap();

        let after: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'exchanges'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(after, before, "the guard writes nothing on a head file");
    }

    /// Coverage is recorded once and read back from storage, and a second
    /// record restates the same history instead of failing.
    #[test]
    fn a_recorded_claim_reads_back_and_can_be_restated() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::schema::SCHEMA_HEAD).unwrap();
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, \
             factory, cursor_origin) VALUES (7, 1, 'uniswap_v3', 1, NULL, '0xf1', 'cold_boot')",
            [],
        )
        .unwrap();
        assert!(!covers_genesis_on_conn(&conn, 1, 7).unwrap());

        mark_covered_on_conn(&conn, 1, 7).unwrap();
        assert!(covers_genesis_on_conn(&conn, 1, 7).unwrap());
        mark_covered_on_conn(&conn, 1, 7).unwrap();
        assert!(covers_genesis_on_conn(&conn, 1, 7).unwrap());
    }

    /// The schema refuses a recorded NON-claim: coverage is historical, so a
    /// stored `0` would be a durable false the predicate would have to distrust.
    #[test]
    fn the_schema_refuses_a_stored_false() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::schema::SCHEMA_HEAD).unwrap();
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, factory) \
             VALUES (7, 1, 'uniswap_v3', 1, '0xf1')",
            [],
        )
        .unwrap();
        assert!(
            conn.execute(
                "UPDATE exchanges SET discovered_from_genesis = 0 WHERE id = 7",
                [],
            )
            .is_err(),
            "the column admits the positive fact only"
        );
    }

    /// Both doors name a row that is not there instead of answering for it.
    #[test]
    fn a_missing_exchange_is_refused_by_both_doors() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::schema::SCHEMA_HEAD).unwrap();
        assert!(matches!(
            mark_covered_on_conn(&conn, 1, 99),
            Err(DbError::MissingRow(_))
        ));
        assert!(matches!(
            covers_genesis_on_conn(&conn, 1, 99),
            Err(DbError::MissingRow(_))
        ));
    }
}
