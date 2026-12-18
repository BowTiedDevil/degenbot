//! Shared recovery-test harness: the one byte-identity DB snapshot both
//! recovery suites compare, over one canonical table list.

use rusqlite::Connection;

/// The relational/evidence tables a recovery test can touch, in stable order.
const TABLES: [&str; 12] = [
    "aave_v3_markets",
    "aave_v3_assets",
    "aave_v3_users",
    "aave_v3_collateral_positions",
    "aave_v3_debt_positions",
    "aave_v3_asset_configs",
    "aave_v3_contracts",
    "erc20_tokens",
    "aave_v3_continuous_cursor",
    "aave_v3_continuous_frames",
    "aave_v3_continuous_deltas",
    "aave_v3_continuous_checkpoints",
];

/// The applied relational rows a recovery must reproduce exactly; the journal
/// rows legitimately change when a branch is replaced, so they are excluded.
const RELATIONAL_TABLES: [&str; 6] = [
    "aave_v3_assets",
    "aave_v3_users",
    "aave_v3_collateral_positions",
    "aave_v3_asset_configs",
    "aave_v3_contracts",
    "erc20_tokens",
];

#[expect(
    clippy::unwrap_used,
    reason = "test-only snapshot helper: rows come from the fixture transaction"
)]
fn dump(conn: &Connection, table: &str) -> Vec<String> {
    let mut statement = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
    let columns = statement.column_count();
    let mut rows = statement.query([]).unwrap();
    let mut out = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        let mut cells = Vec::with_capacity(columns);
        for index in 0..columns {
            cells.push(format!("{:?}", row.get_ref(index).unwrap()));
        }
        out.push(cells.join("|"));
    }
    out.sort();
    out
}

fn snapshot(conn: &Connection, tables: &[&str]) -> Vec<(String, Vec<String>)> {
    tables
        .iter()
        .map(|table| ((*table).to_string(), dump(conn, table)))
        .collect()
}

/// Snapshot every relational/evidence table in the canonical list.
#[must_use]
pub(crate) fn state(conn: &Connection) -> Vec<(String, Vec<String>)> {
    snapshot(conn, &TABLES)
}

/// Snapshot only the applied relational rows (journal rows excluded).
#[must_use]
pub(crate) fn relational_state(conn: &Connection) -> Vec<(String, Vec<String>)> {
    snapshot(conn, &RELATIONAL_TABLES)
}
