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
//! states the fact. [`apply_step`] is the definition-aware body shared by
//! schema v21 and its v22 repair step.

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::DbError;

/// The `exchanges` column that states the fact, named once so the migration's
/// guard, the doors, and any consumer's own read agree on the spelling.
pub const DISCOVERY_COVERAGE_COLUMN: &str = "discovered_from_genesis";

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

/// The schema head's `exchanges` DDL — the ONE source of the coverage
/// column's definition, its CHECK included. The v21 step derives both the
/// `ALTER TABLE ADD COLUMN` text and the rebuild shape from it, so a fresh file
/// and an upgraded one cannot state different constraints.
fn head_exchanges_ddl() -> Result<&'static str, rusqlite::Error> {
    const MARKER: &str = "CREATE TABLE IF NOT EXISTS exchanges (";
    let head = crate::schema::SCHEMA_HEAD;
    let start = head.find(MARKER).ok_or(rusqlite::Error::InvalidQuery)?;
    let rest = &head[start..];
    let end = rest.find("\n);").ok_or(rusqlite::Error::InvalidQuery)? + 3;
    Ok(&rest[..end])
}

/// The coverage column definition exactly as the schema head spells it, with
/// the trailing comma the table body carries removed.
fn head_column_def() -> Result<&'static str, rusqlite::Error> {
    head_exchanges_ddl()?
        .lines()
        .map(str::trim)
        .map(|line| line.strip_suffix(',').map_or(line, |trimmed| trimmed))
        .find(|line| {
            line.strip_prefix(DISCOVERY_COVERAGE_COLUMN)
                .is_some_and(|rest| rest.starts_with(' '))
        })
        .ok_or(rusqlite::Error::InvalidQuery)
}

/// Apply the definition-aware discovery-coverage step inside the caller's
/// transaction: add the coverage column where it is absent, and enforce the
/// head's CHECK if a prior file carries the column without it.
///
/// Schema v21 runs this body on files stamped behind it, and the v22 repair
/// step runs it again for files the v21 name-only guard already stamped with a
/// plain `BOOLEAN` column (a file stamped at the target version never replays
/// the earlier step). The guard is why this body is code rather than a DDL
/// batch: `SQLite` has no `ADD COLUMN IF NOT EXISTS`, and a file whose baseline
/// step already replayed the current head carries the column already — the same
/// file the release matrix stamps behind the binary to prove a forward upgrade.
/// A genuine pre-v21 file gains the column with its rows, ids, and checks
/// untouched. A file already carrying a column NAMED `discovered_from_genesis`
/// but without the head's definition (a plain `BOOLEAN`) is rebuilt to the
/// head's table shape: matching by name alone would leave the unconstrained
/// column in place.
///
/// # Errors
///
/// The step's `SQLite` failure; the caller rolls the step's transaction back and
/// states this in its failure context.
pub(crate) fn apply_step(conn: &Connection) -> Result<(), rusqlite::Error> {
    let column_def = head_column_def()?;
    let column_present = has_column(conn, DISCOVERY_COVERAGE_COLUMN)?;
    if !column_present {
        conn.execute_batch(&format!("ALTER TABLE exchanges ADD COLUMN {column_def};"))?;
        return Ok(());
    }
    let stored: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'exchanges'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if stored
        .as_deref()
        .is_some_and(|ddl| ddl.contains(column_def))
    {
        return Ok(());
    }
    rebuild_exchanges_from_head(conn)
}

/// Whether `exchanges` declares a column named `column`, regardless of its
/// definition. A plain `BOOLEAN` is present by name but is NOT the checked
/// column, so the caller verifies the stored definition before skipping.
fn has_column(conn: &Connection, column: &str) -> Result<bool, rusqlite::Error> {
    let names = column_names(conn, "exchanges")?;
    Ok(names.iter().any(|name| name == column))
}

/// Column names of `table` in declaration order.
fn column_names(conn: &Connection, table: &str) -> Result<Vec<String>, rusqlite::Error> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(names)
}

/// Rebuild `exchanges` with the schema head's exact DDL, copying every column
/// the old table and the head share. Called inside the step's transaction with
/// the migration runner's foreign-key guard off, so dropping the referenced
/// table is permitted. A stored value the head's CHECK refuses fails the copy
/// and rolls the step back rather than being silently rewritten.
fn rebuild_exchanges_from_head(conn: &Connection) -> Result<(), rusqlite::Error> {
    const HEAD_PREFIX: &str = "CREATE TABLE IF NOT EXISTS exchanges";
    const REBUILT_PREFIX: &str = "CREATE TABLE exchanges_rebuild";
    let rebuilt_ddl = head_exchanges_ddl()?.replacen(HEAD_PREFIX, REBUILT_PREFIX, 1);
    let old_columns = column_names(conn, "exchanges")?;
    conn.execute_batch(&rebuilt_ddl)?;
    let new_columns = column_names(conn, "exchanges_rebuild")?;
    let columns = new_columns
        .into_iter()
        .filter(|name| old_columns.contains(name))
        .map(|name| format!("\"{}\"", name.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ");
    conn.execute_batch(&format!(
        "INSERT INTO exchanges_rebuild ({columns}) SELECT {columns} FROM exchanges;\n\
         DROP TABLE exchanges;\n\
         ALTER TABLE exchanges_rebuild RENAME TO exchanges;"
    ))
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

    /// The schema head is the ONE source of the column definition, and the
    /// step extracts the same text the head spells.
    #[test]
    fn the_head_states_the_checked_definition_once() {
        let definition = head_column_def().unwrap();
        assert!(
            definition.starts_with(DISCOVERY_COVERAGE_COLUMN),
            "extracted definition names the coverage column: {definition}"
        );
        assert!(
            definition.contains("CHECK"),
            "the extracted definition carries the CHECK: {definition}"
        );
        assert_eq!(
            crate::schema::SCHEMA_HEAD.matches(definition).count(),
            1,
            "the head spells the definition exactly once"
        );
    }

    fn normalized_sql(sql: &str) -> String {
        sql.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// An ALTER-upgraded file records the column inline before PRIMARY KEY
    /// rather than on its own head line, but the token stream and the enforced
    /// CHECK match the head: the divergence is formatting only.
    #[test]
    fn an_upgraded_file_matches_the_head_shape_and_enforcement() {
        let head = Connection::open_in_memory().unwrap();
        head.execute_batch(crate::schema::SCHEMA_HEAD).unwrap();
        let fresh_ddl: String = head
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'exchanges'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        let upgraded = Connection::open_in_memory().unwrap();
        v20(&upgraded);
        apply_step(&upgraded).unwrap();
        let upgraded_ddl: String = upgraded
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'exchanges'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        assert_ne!(
            upgraded_ddl, fresh_ddl,
            "SQLite's ALTER writes the added column inline, a known formatting divergence"
        );
        assert_eq!(
            normalized_sql(&upgraded_ddl),
            normalized_sql(&fresh_ddl),
            "the upgraded table's tokens match the head's"
        );

        for conn in [&head, &upgraded] {
            conn.execute(
                "INSERT INTO exchanges (id, chain_id, name, active, factory) \
                 VALUES (9, 1, 'uniswap_v3', 1, '0xf1')",
                [],
            )
            .unwrap();
            assert!(
                conn.execute(
                    "UPDATE exchanges SET discovered_from_genesis = 0 WHERE id = 9",
                    [],
                )
                .is_err(),
                "both shapes refuse the non-claim"
            );
            conn.execute(
                "UPDATE exchanges SET discovered_from_genesis = 1 WHERE id = 9",
                [],
            )
            .unwrap();
        }
    }

    /// A pre-existing plain BOOLEAN column is NOT the checked column: the step
    /// rebuilds the table to the head's shape, preserving the row and enforcing
    /// the CHECK the name-only guard would have skipped.
    #[test]
    fn a_plain_boolean_column_is_rebuilt_and_checked() {
        let conn = Connection::open_in_memory().unwrap();
        v20(&conn);
        conn.execute_batch("ALTER TABLE exchanges ADD COLUMN discovered_from_genesis BOOLEAN;")
            .unwrap();
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, \
             factory, cursor_origin, discovered_from_genesis) \
             VALUES (8, 1, 'uniswap_v3', 1, 6100, '0xf1', 'forward', 1)",
            [],
        )
        .unwrap();

        apply_step(&conn).unwrap();

        let definition = head_column_def().unwrap();
        let stored: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'exchanges'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            stored.contains(definition),
            "the rebuilt table carries the head's checked definition"
        );
        let preserved: (i64, i64, Option<i64>) = conn
            .query_row(
                "SELECT last_update_block, active, discovered_from_genesis \
                 FROM exchanges WHERE id = 8",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(preserved, (6_100, 1, Some(1)));
        assert!(
            conn.execute(
                "UPDATE exchanges SET discovered_from_genesis = 0 WHERE id = 8",
                [],
            )
            .is_err(),
            "the rebuilt column enforces the CHECK"
        );
    }

    /// A plain column already storing `0` cannot be carried into the checked
    /// shape: the rebuild refuses it instead of rewriting the stored history.
    #[test]
    fn a_plain_boolean_column_storing_zero_fails_the_rebuild() {
        let conn = Connection::open_in_memory().unwrap();
        v20(&conn);
        conn.execute_batch("ALTER TABLE exchanges ADD COLUMN discovered_from_genesis BOOLEAN;")
            .unwrap();
        conn.execute(
            "UPDATE exchanges SET discovered_from_genesis = 0 WHERE id = 7",
            [],
        )
        .unwrap();

        assert!(
            apply_step(&conn).is_err(),
            "the head's CHECK refuses the durable lie"
        );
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
