//! Shared write-substrate helpers.

use super::{DbError, OptionalExtension};

/// Parse a decimal `VARCHAR(78)` `U256` cell — the stored form of every
/// `BigInteger` column these write fns read back (position balances,
/// `stk_aave_balance`, `last_index`).
///
/// # Errors
///
/// Returns [`DbError::Decode`] if the string is not a valid decimal
/// `U256`.
pub(super) fn parse_decimal_u256(s: &str) -> Result<alloy::primitives::U256, DbError> {
    // One strict decimal read (degenbot_core::hex_utils): an empty or
    // whitespace-only body refuses — ruint reads "" as zero — and a 0x prefix
    // is not a decimal spelling.
    degenbot_core::hex_utils::parse_decimal_body::<alloy::primitives::U256>(s)
        .map_err(|e| DbError::Decode(format!("bad decimal U256 {s:?}: {e}")))
}

/// The one existing-row probe behind every `existing_*` lookup:
/// `prepare_cached` (the compiled statement is cached across calls — banked
/// once here for every constant-SQL single-row shape) + `query_row` returning
/// the first column as an `Option<i64>` id.
pub(super) fn existing_row_id(
    conn: &rusqlite::Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Option<i64>, DbError> {
    let mut s = conn.prepare_cached(sql)?;
    Ok(s.query_row(params, |r| r.get(0)).optional()?)
}

#[cfg(test)]
mod tests {
    use super::parse_decimal_u256;

    /// The empty-body family at the write-substrate decimal door: "" (the empty string),
    /// `"  "`, `"0x"` and `"0X"` refuse instead of fabricating zero.
    #[test]
    fn the_write_decimal_door_refuses_empty_bodies_in_every_spelling() {
        for text in ["", "  ", "0x", "0X", "0x  ", " 0X "] {
            assert!(
                parse_decimal_u256(text).is_err(),
                "decimal cell {text:?} must refuse an empty body"
            );
        }
        assert!(parse_decimal_u256("42").is_ok());
        // The door never trimmed: a padded cell refused before the strict reader
        // landed and must refuse again.
        for text in [" 42 ", " 42", "42 ", "\t42"] {
            assert!(
                parse_decimal_u256(text).is_err(),
                "decimal cell {text:?} must refuse a padded body"
            );
        }
    }
}
