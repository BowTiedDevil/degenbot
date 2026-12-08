//! Boundary decoders — the `VARCHAR(78)` ↔ `U256` and `VARCHAR(42)` ↔ `Address`
//! conversions.
//!
//! Every EVM integer column is stored as a `VARCHAR(78)` decimal string (mirrors
//! Python's `IntMappedToString` `TypeDecorator`); these helpers parse to
//! [`alloy::primitives::U256`] at the row-decode boundary via
//! the strict decimal read (`degenbot_core::hex_utils::parse_decimal_quantity`,
//! which refuses an empty body ruint would read as zero) (and re-encode via
//! `u256.to_string()`). Zero
//! schema change vs. the Alembic-head DBs — the round-trip is lossless across
//! the full 32-byte EVM range (`U256::MAX` = 78 decimal digits).

use alloy::primitives::{Address, U256};

use crate::error::DbError;

/// Decode a non-null `VARCHAR(78)` column value to [`U256`].
pub(crate) fn decode_u256(s: &str) -> Result<U256, DbError> {
    // One strict decimal read (degenbot_core::hex_utils): an empty or
    // whitespace-only body refuses — ruint reads "" as zero — and a 0x prefix
    // is not a decimal spelling.
    degenbot_core::hex_utils::parse_decimal_quantity::<U256>(s)
        .map_err(|e| DbError::Decode(format!("u256 parse of {s:?}: {e}")))
}

/// Decode a signed-decimal `liquidity_net` TEXT value to `i128` (the on-chain
/// int128 width). Upper ticks carry a negative net, stored as a signed decimal
/// string (Python `str(int)`), and the value round-trips byte-identically as
/// that signed decimal; an out-of-range or malformed row is a decode error
/// rather than a silent wraparound.
///
/// # Errors
///
/// Returns [`DbError::Decode`] if the value is not a valid signed decimal
/// or falls outside the int128 range.
pub(crate) fn decode_i128_net(s: &str) -> Result<i128, DbError> {
    s.trim()
        .parse::<i128>()
        .map_err(|e| DbError::Decode(format!("i128 parse of {s:?}: {e}")))
}

/// Decode a nullable `VARCHAR(78)` column value to `Option<U256>`.
///
/// # Errors
///
/// Returns [`DbError::Decode`] if the non-null value is not a valid `U256`.
// Deliberately reference-free: the aave row decoders inline their own optional
// decode (see `RowGet for Option<U256>` in rows/aave.rs) so this helper stays
// unreferenced and its `expect` below stays fulfilled.
#[expect(dead_code)]
pub(crate) fn decode_opt_u256(s: Option<&str>) -> Result<Option<U256>, DbError> {
    s.map(decode_u256).transpose()
}

/// Decode a non-null `VARCHAR(42)` checksummed address to [`Address`].
///
/// Addresses are stored EIP-55 checksummed (Python `ChecksummedAddress`); this
/// validates the checksum, matching the Python reader's `get_checksum_address`.
pub(crate) fn decode_address(s: &str) -> Result<Address, DbError> {
    Address::parse_checksummed(s, None)
        .map_err(|e| DbError::Decode(format!("address parse of {s:?}: {e}")))
}

/// Decode a nullable `VARCHAR(42)` checksummed address.
///
/// # Errors
///
/// Returns [`DbError::Decode`] if the non-null value fails the EIP-55 checksum.
pub(crate) fn decode_opt_address(s: Option<&str>) -> Result<Option<Address>, DbError> {
    s.map(decode_address).transpose()
}

/// Re-encode a [`U256`] to its `VARCHAR(78)` decimal-string form (the
/// inverse of [`decode_u256`]); used at any future write boundary and by the
/// parity fixture to compare against the Python-side decimal strings.
#[must_use]
pub fn encode_u256(v: &U256) -> String {
    v.to_string()
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_full_u256_range() {
        let cases = [
            U256::ZERO,
            U256::from(1u64),
            U256::from(i64::MAX as u64) + U256::from(1u64), // first value beyond i64
            U256::from(2u64).pow(U256::from(130u64)),       // comfortably beyond i64
            U256::MAX,
        ];
        for v in cases {
            let s = encode_u256(&v);
            assert!(s.len() <= 78, "{s} exceeds VARCHAR(78)");
            let back = decode_u256(&s).unwrap();
            assert_eq!(v, back, "{s} did not round-trip");
        }
    }

    #[test]
    fn rejects_malformed() {
        assert!(decode_u256("not-a-number").is_err());
        assert!(decode_u256("-1").is_err()); // negatives aren't valid U256 strings
    }

    /// The empty-body family at the row-decode door: "" (the empty string), `"  "`, `"0x"` and
    /// `"0X"` refuse instead of fabricating zero — ruint reads "" as zero in
    /// every radix and its `FromStr` delegates.
    #[test]
    fn the_row_decode_door_refuses_empty_bodies_in_every_spelling() {
        for text in ["", "  ", "0x", "0X", "0x  ", " 0X "] {
            assert!(
                decode_u256(text).is_err(),
                "u256 cell {text:?} must refuse an empty body"
            );
        }
    }

    #[test]
    fn address_round_trip() {
        let s = "0x236aa50979D5f3De3Bd1Eeb40E81137F22ab794b"; // checksummed
        let a = decode_address(s).unwrap();
        assert_eq!(a.to_checksum(None), s);
        assert!(decode_address("0x236aa50979d5f3de3bd1eeb40e81137f22ab794b").is_err());
        // bad checksum
    }
}
