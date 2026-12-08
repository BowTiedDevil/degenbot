//! Shared capture-JSONL parsing for this package's replay instruments
//! (`concentrated_liquidity_solve_replay`, `mixed_solve_replay`).
//!
//! The module owns row parsing and fixture-path resolution only; error policy
//! (fatal vs skip-and-continue) and the per-harness env knobs stay in each
//! program's `main`. Error strings are part of the replays' observable output,
//! so they are the parsers' contract, not diagnostics.

use alloy::primitives::U256;
use degenbot_pools::state::int_v3_hop::IntV3TickRangeHop;
use serde_json::Value;

/// Parse a captured `u256` string in ruint's `FromStr` domain — the reader the
/// capture rows have always gone through (`text.trim().parse::<U256>()`): a
/// `0x`/`0X` prefix selects hex, `0o`/`0O` octal and `0b`/`0B` binary, and
/// anything else is DECIMAL. The door's historical outer trim stays.
///
/// # Errors
///
/// Returns the parser's message when `s` is not a number of that domain, or is
/// wider than a `U256`. A digit-free body refuses — ruint reads `""` as zero in
/// every radix and skips `_` separators.
pub fn u256(s: &str) -> Result<U256, String> {
    degenbot_core::hex_utils::parse_prefixed_quantity::<U256>(s.trim()).map_err(|e| e.to_string())
}

/// Read a required string field from a capture row.
///
/// # Errors
///
/// Returns `missing {k}` when the field is absent or is not a JSON string.
pub fn str_field(v: &Value, k: &str) -> Result<String, String> {
    v.get(k)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing {k}"))
        .map(String::from)
}

/// Parse one captured concentrated liquidity range into an [`IntV3TickRangeHop`] (decimal-string
/// prices, `u128` liquidity, `u64` gamma/fee, word-boundary price list).
///
/// # Errors
///
/// Returns a message naming the missing or malformed field (`word_boundary_prices`,
/// `liquidity`, `sqrt_price_x96`, `gamma_numer`, `fee_denom`, `zero_for_one`, a
/// non-string word-boundary price, or the integer parser's own message).
pub fn range(v: &Value) -> Result<IntV3TickRangeHop, String> {
    degenbot_pools::solve::capture::parse_capture_range(v, 0, 0).map_err(|error| error.to_string())
}

/// Resolve the capture path: CLI arg 1 if present, else the named default
/// fixture resolved through `solve::fixtures`.
#[must_use]
pub fn capture_arg(args: &[String], default_fixture: &str) -> String {
    args.get(1).cloned().unwrap_or_else(|| {
        degenbot_pools::solve::fixtures::fixture_path(default_fixture)
            .to_string_lossy()
            .into_owned()
    })
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::{u256, U256};

    /// The empty-body family at the replay row's u256 door: "" (the empty string), `"  "`,
    /// `"0x"` and `"0X"` refuse instead of fabricating zero.
    #[test]
    fn the_replay_u256_door_refuses_empty_bodies_in_every_spelling() {
        for text in ["", "  ", "0x", "0X", "0x  ", " 0X "] {
            assert!(u256(text).is_err(), "{text:?} must refuse an empty body");
        }
        assert_eq!(u256("123").unwrap(), U256::from(123u64));

        // The domain is the old `s.trim().parse::<U256>()` one — ruint's
        // `FromStr`: 0x/0X hex, 0o/0O octal, 0b/0B binary, else DECIMAL — around
        // this door's historical outer trim.
        for (text, expected) in [
            ("0x10", 16u64),
            ("0o10", 8),
            ("0b10", 2),
            ("10", 10),
            (" 123 ", 123),
        ] {
            assert_eq!(u256(text).unwrap(), U256::from(expected), "{text:?}");
        }
        for text in ["_", "0x_"] {
            assert!(
                u256(text).is_err(),
                "{text:?} must refuse a digit-free body"
            );
        }
    }
}
