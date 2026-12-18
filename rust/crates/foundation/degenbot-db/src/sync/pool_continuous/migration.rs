//! The v14 pool-continuous schema step: the exchange's hash-bearing anchor, the two
//! widened CHECK constraints, and the pool family's evidence relations (ADR-111
//! D3/D7, Q12).
//!
//! The step is additive to every relational row and idempotent: a fresh standalone
//! file already carries the whole shape, so each probe finds its own artefact
//! present and writes nothing. A deployed file evolves by DDL alone —
//! `ALTER TABLE ... ADD COLUMN` appends the anchor at the end of the column list,
//! and a CHECK constraint `SQLite` cannot alter in place is widened by the
//! documented rebuild: stage the table under a temporary name, recreate it from the
//! head DDL, copy the rows across, drop the stage.

use rusqlite::{params, Connection, OptionalExtension};

/// The exact `exchanges` DDL the schema head states: the rebuild recreates the table
/// from this text, so a rebuilt table and a fresh one are one schema.
const EXCHANGES_DDL: &str = "\
CREATE TABLE IF NOT EXISTS exchanges (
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

/// The exact `updater_run_registry` DDL the schema head states.
const REGISTRY_DDL: &str = crate::migrations::RUN_REGISTRY_DDL;

/// Every `exchanges` column the rebuild copies, in the schema head's order.
const EXCHANGES_COLUMNS: &str = "id, chain_id, name, active, last_update_block, factory, \
    deployer, cursor_origin, last_update_block_hash";

/// Every `updater_run_registry` column the rebuild copies, in the schema head's
/// order.
const REGISTRY_COLUMNS: &str = "projection_key, database_identity, run_id, writer_epoch, \
    process_id, mode, fence_device, fence_inode, lifecycle, stop_reason, cursor, cursor_hash, \
    cursor_origin, observed_head, observed_finalized, heartbeat_at_ms, started_at_ms, \
    stopped_at_ms, evidence_rows, evidence_bytes, checkpoint_identity, \
    continuous_eligibility, continuous_observed_finalized, continuous_observed_at_ms, \
    last_error, disposition, record_origin, predecessor_run_id, superseded_origin, \
    record_version, clear_ack_at_ms, clear_ack_reason, clear_ack_record_version, \
    clear_ack_predecessor_run_id, clear_ack_record_origin, refused_target_spec, refused_family";

/// Whether `table` already has the column `column`.
fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, rusqlite::Error> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(names.iter().any(|name| name == column))
}

/// Whether `table`'s stored DDL already states `fragment`, comparing
/// whitespace-insensitively so reformatting the head DDL does not retrigger a
/// rebuild. A query error propagates rather than reading as "column missing"
/// and taking the destructive rebuild branch.
fn states(conn: &Connection, table: &str, fragment: &str) -> Result<bool, rusqlite::Error> {
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![table],
            |row| row.get(0),
        )
        .optional()?;
    let compact = |text: &str| -> String {
        text.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
    };
    Ok(sql.is_some_and(|sql| compact(&sql).contains(&compact(fragment))))
}

/// Recreate `table` from `ddl` and copy `columns` across, preserving every row.
fn rebuild(
    conn: &Connection,
    table: &str,
    ddl: &str,
    columns: &str,
) -> Result<(), rusqlite::Error> {
    let staged = format!("{table}__v14_staged");
    conn.execute_batch(&format!("DROP TABLE IF EXISTS {staged};"))?;
    conn.execute_batch("PRAGMA legacy_alter_table = ON;")?;
    let outcome = (|| -> Result<(), rusqlite::Error> {
        conn.execute_batch(&format!("ALTER TABLE {table} RENAME TO {staged};"))?;
        conn.execute_batch(ddl)?;
        conn.execute_batch(&format!(
            "INSERT INTO {table} ({columns}) SELECT {columns} FROM {staged};"
        ))?;
        conn.execute_batch(&format!("DROP TABLE {staged};"))
    })();
    conn.execute_batch("PRAGMA legacy_alter_table = OFF;")?;
    outcome
}

/// Apply the v14 step inside the caller's transaction.
///
/// # Errors
///
/// The step's `SQLite` failure; the caller rolls the step's transaction back and
/// states this in its failure context.
pub(crate) fn apply_pool_continuous_step(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(include_str!("../../continuous_evidence.sql"))?;
    if !has_column(conn, "exchanges", "last_update_block_hash")? {
        conn.execute_batch(
            "ALTER TABLE exchanges ADD COLUMN last_update_block_hash VARCHAR(66) \
             CHECK (last_update_block_hash IS NULL OR \
             (substr(last_update_block_hash, 1, 2) = '0x' AND length(last_update_block_hash) = 66));",
        )?;
    }
    if !states(conn, "exchanges", "'continuous'")? {
        rebuild(conn, "exchanges", EXCHANGES_DDL, EXCHANGES_COLUMNS)?;
    }
    if !states(conn, "updater_run_registry", "'follow_phase_owed'")? {
        rebuild(conn, "updater_run_registry", REGISTRY_DDL, REGISTRY_COLUMNS)?;
    }
    Ok(())
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// The `exchanges` shape a v13 file carried: the two-meaning origin CHECK and no
    /// anchor hash column.
    const EXCHANGES_V13: &str = "\
CREATE TABLE exchanges (
\tid INTEGER NOT NULL,
\tchain_id INTEGER NOT NULL,
\tname TEXT NOT NULL,
\tactive BOOLEAN NOT NULL,
\tlast_update_block INTEGER,
\tfactory VARCHAR(42) NOT NULL,
\tdeployer VARCHAR(42),
\tcursor_origin TEXT CHECK (cursor_origin IS NULL OR cursor_origin IN ('cold_boot', 'forward')),
\tPRIMARY KEY (id)
);";

    /// The relations a child table keeps by name across a parent's rebuild.
    const CHILD_DDL: &str = "\
CREATE TABLE pools (
\tid INTEGER NOT NULL,
\texchange_id INTEGER NOT NULL,
\tPRIMARY KEY (id),
\tFOREIGN KEY(exchange_id) REFERENCES exchanges (id)
);";

    fn v13(conn: &Connection) {
        conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        conn.execute_batch(EXCHANGES_V13).unwrap();
        conn.execute_batch(
            &crate::migrations::RUN_REGISTRY_DDL.replace(", 'follow_phase_owed'", ""),
        )
        .unwrap();
        conn.execute_batch(CHILD_DDL).unwrap();
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory, \
             cursor_origin) VALUES (1, 1, 'uniswap_v3', 1, 7, '0xf1', 'forward')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO pools (id, exchange_id) VALUES (1, 1)", [])
            .unwrap();
        conn.execute(
            "INSERT INTO updater_run_registry (projection_key, database_identity, lifecycle, \
             disposition, record_origin, record_version) \
             VALUES ('pool-exchange:1:1', 'db', 'stopped', 'clean', 'run_owned', 1)",
            [],
        )
        .unwrap();
    }

    fn columns_named(conn: &Connection, table: &str) -> Vec<String> {
        let mut statement = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    #[test]
    fn the_step_widens_both_checks_and_keeps_every_row_and_child_reference() {
        let conn = Connection::open_in_memory().unwrap();
        v13(&conn);

        apply_pool_continuous_step(&conn).unwrap();

        assert!(
            columns_named(&conn, "exchanges").contains(&"last_update_block_hash".to_string()),
            "the anchor column is appended"
        );
        let row: (i64, Option<String>) = conn
            .query_row(
                "SELECT last_update_block, last_update_block_hash FROM exchanges WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, (7, None), "the marker survives, unanchored");
        let hash = format!("0x{}", "00".repeat(32));
        conn.execute(
            "UPDATE exchanges SET cursor_origin = 'continuous', last_update_block_hash = ?1 \
             WHERE id = 1",
            params![hash],
        )
        .expect("the widened origin CHECK admits a proven lineage");
        let hash: String = conn
            .query_row(
                "SELECT last_update_block_hash FROM exchanges WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            hash.len(),
            66,
            "the anchor hash is a rendered 32-byte value"
        );
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        let violations: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            violations, 0,
            "the child table's reference follows the rebuilt parent by name"
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM pools", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1,
            "the child's rows survive the rebuild"
        );

        conn.execute(
            "UPDATE updater_run_registry SET stop_reason = 'follow_phase_owed' \
             WHERE projection_key = 'pool-exchange:1:1'",
            [],
        )
        .expect("the widened stop-reason CHECK admits the deferred outcome");
        for table in [
            "pool_exchange_continuous_frames",
            "pool_exchange_continuous_deltas",
            "pool_exchange_continuous_checkpoints",
        ] {
            let count: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap();
            assert_eq!(
                count, 0,
                "the {table} evidence relation exists and starts empty"
            );
        }
    }

    #[test]
    fn the_step_is_idempotent_and_leaves_one_head() {
        let conn = Connection::open_in_memory().unwrap();
        v13(&conn);

        apply_pool_continuous_step(&conn).unwrap();
        let first: Vec<String> = {
            let mut statement = conn
                .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .unwrap();
            statement
                .query_map([], |row| {
                    Ok(format!(
                        "{}: {}",
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?
                    ))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        apply_pool_continuous_step(&conn).unwrap();
        let second: Vec<String> = {
            let mut statement = conn
                .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .unwrap();
            statement
                .query_map([], |row| {
                    Ok(format!(
                        "{}: {}",
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?
                    ))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            first, second,
            "every probe finds its own artefact present, so a replayed step writes nothing"
        );
    }

    #[test]
    fn states_is_whitespace_insensitive_and_reports_a_missing_table_as_absent() {
        let conn = Connection::open_in_memory().unwrap();
        assert!(!states(&conn, "absent", "'continuous'").unwrap());
        conn.execute_batch(
            "CREATE TABLE exchange_like (cursor_origin TEXT CHECK (cursor_origin IN (\n 'continuous'\n)));",
        )
        .unwrap();
        assert!(states(&conn, "exchange_like", "'continuous'").unwrap());
    }
}
