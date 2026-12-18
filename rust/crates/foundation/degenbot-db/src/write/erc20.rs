//! ERC-20 token get-or-create, with the existing-row metadata backfill.
//!
//! The construction-time metadata update is not here: it routes through
//! [`crate::metadata::MetadataWriter`], the capability that owns that one
//! write.

use super::util::existing_row_id;
use super::{params, DbError, DegenbotDb};
use crate::identity::next_identity_id_on_conn;

fn existing_erc20_token(
    conn: &rusqlite::Connection,
    chain: i64,
    address: &str,
) -> Result<Option<i64>, DbError> {
    existing_row_id(
        conn,
        "SELECT id FROM erc20_tokens WHERE chain = ?1 AND address = ?2",
        params![chain, address],
    )
}
impl DegenbotDb {
    conn_writer! {
        /// Get-or-create an `erc20_tokens` row by `(chain, address)`. Port of
        /// `db_assets.py::get_or_create_erc20_token`. On create, inserts with
        /// caller-supplied metadata (`name` / `symbol` / `decimals`); the
        /// Python path RPC-fetches these via `_fetch_erc20_token_metadata` — that
        /// fetch is `stays-python` (the driver computes + passes them in). Pass
        /// `None` for each to leave the column `NULL` (matches the Python
        /// "metadata fetch returned None" trajectory).
        ///
        /// # Errors
        ///
        /// Returns [`DbError::Sqlite`] on a query failure. `address` stored
        /// verbatim.
        fn get_or_create_erc20_token, get_or_create_erc20_token_on_conn(
            conn: &rusqlite::Connection,
            chain: i64,
            address: &str,
            name: Option<&str>,
            symbol: Option<&str>,
            decimals: Option<i64>,
        ) -> Result<i64, DbError> {
            if let Some(id) = existing_erc20_token(conn, chain, address)? {
                // Fill only NULL metadata cells on the existing row with the
                // freshly-passed values: COALESCE keeps every populated cell
                // untouched, and the OR predicate limits the write to rows with
                // at least one NULL cell. A populated non-NULL value is
                // permanent.
                if name.is_some() || symbol.is_some() || decimals.is_some() {
                    conn.execute(
                        "UPDATE erc20_tokens SET \
                         name = COALESCE(name, ?2), \
                         symbol = COALESCE(symbol, ?3), \
                         decimals = COALESCE(decimals, ?4) \
                         WHERE id = ?1 AND \
                         (name IS NULL OR symbol IS NULL OR decimals IS NULL)",
                        params![id, name, symbol, decimals],
                    )?;
                }
                return Ok(id);
            }
            let id = next_identity_id_on_conn(conn, "erc20_tokens")?;
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![id, chain, address, name, symbol, decimals],
            )?;
            Ok(id)
        }
    }
}
