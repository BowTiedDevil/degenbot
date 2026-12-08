//! Pure-Rust hex encoding and decoding utilities.
//!
//! These functions have no `PyO3` dependency and can be used from the Rust core
//! without pulling in Python bindings.
//!
//! [`decode_hex`] adds what alloy's decoder rejects: an optional `0x`/`0X`
//! prefix and odd-length input padded with a leading zero.
//!
//! [`strip_hex_prefix`] owns the workspace's one prefix rule: at most one
//! `0x`/`0X`, refused when a second follows. alloy's decoder strips a prefix of
//! its own, so a caller that prefilters the text and hands the body on reads
//! `0x0xdead` as `dead` unless it applies this rule first.

/// Error type for hex decoding failures.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum HexError {
    /// Invalid hex string.
    #[error("Invalid hex string: {0}")]
    InvalidHex(String),
}

/// Strip at most one `0x`/`0X` prefix, refusing text that carries another.
///
/// This is the workspace's single prefix rule: every door that decodes hex
/// bytes itself (a `bytes32` field, a database column, a JSON-RPC quantity)
/// applies it rather than growing a second decoder.
///
/// # Errors
///
/// Returns `HexError::InvalidHex` when the body after the stripped prefix still
/// starts with `0x`/`0X` — the shape that a single `strip_prefix` plus a
/// prefix-tolerant decoder would otherwise read as plain hex.
///
/// # Examples
///
/// ```
/// use degenbot_core::hex_utils::strip_hex_prefix;
///
/// assert_eq!(strip_hex_prefix("0xdead").unwrap(), "dead");
/// assert_eq!(strip_hex_prefix("0Xdead").unwrap(), "dead");
/// assert_eq!(strip_hex_prefix("dead").unwrap(), "dead");
/// assert!(strip_hex_prefix("0x0xdead").is_err());
/// ```
pub fn strip_hex_prefix(text: &str) -> Result<&str, HexError> {
    let body = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    if body.starts_with("0x") || body.starts_with("0X") {
        return Err(HexError::InvalidHex(format!(
            "{text:?} carries more than one 0x prefix"
        )));
    }
    Ok(body)
}

/// Decode a hex string (with at most one "0x" prefix) to bytes.
///
/// Handles odd-length strings by padding with a leading zero.
///
/// # Errors
///
/// Returns `HexError::InvalidHex` if the hex string is invalid, including text
/// that carries a second `0x`/`0X` prefix.
///
/// # Examples
///
/// ```
/// use degenbot_core::hex_utils::decode_hex;
///
/// let bytes = decode_hex("0xdeadbeef").unwrap();
/// assert_eq!(bytes, vec![0xde, 0xad, 0xbe, 0xef]);
///
/// // Odd length is padded with a leading zero
/// let bytes = decode_hex("0x123").unwrap();
/// assert_eq!(bytes, vec![0x01, 0x23]);
/// ```
pub fn decode_hex(hex_str: &str) -> Result<Vec<u8>, HexError> {
    let stripped = strip_hex_prefix(hex_str)?;
    // Avoid allocating an intermediate String for the common case (even length).
    if stripped.len() % 2 == 1 {
        let mut s = String::with_capacity(stripped.len() + 1);
        s.push('0');
        s.push_str(stripped);
        alloy::hex::decode(&s).map_err(|e| HexError::InvalidHex(e.to_string()))
    } else {
        alloy::hex::decode(stripped).map_err(|e| HexError::InvalidHex(e.to_string()))
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::decode_hex;

    #[test]
    fn one_prefix_or_none_decodes() {
        let expected = vec![0xde, 0xad, 0xbe, 0xef];
        assert_eq!(decode_hex("0xdeadbeef").unwrap(), expected);
        assert_eq!(decode_hex("0Xdeadbeef").unwrap(), expected);
        assert_eq!(decode_hex("deadbeef").unwrap(), expected);
    }

    #[test]
    fn a_second_prefix_is_refused_in_every_spelling() {
        for text in [
            "0x0xdeadbeef",
            "0x0Xdeadbeef",
            "0X0xdeadbeef",
            "0X0Xdeadbeef",
        ] {
            let error = decode_hex(text).expect_err("a second prefix is not hex");
            assert!(
                error.to_string().contains("more than one"),
                "{text}: {error}"
            );
        }
    }
}
