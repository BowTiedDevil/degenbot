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
    /// An empty or whitespace-only integer body. Refused because ruint's
    /// `from_str_radix("", radix)` answers `Ok(ZERO)` in every radix — the
    /// zero the text never carried.
    #[error("Empty body: {0}")]
    EmptyBody(String),
    /// A non-empty integer body its radix does not read.
    #[error("Invalid integer: {0}")]
    InvalidInteger(String),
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

/// A radix parser the strict quantity readers dispatch to: [`u64`]/[`u128`]
/// (std) and `U256` (ruint) disagree on an empty body — ruint's
/// `from_str_radix("", radix)` answers `Ok(ZERO)` in every radix and its
/// `FromStr` delegates — so the strict rule normalizes them through one seam.
pub trait RadixParse: Sized {
    /// Parse `body` (no sign, no prefix, no whitespace) in `radix`.
    ///
    /// # Errors
    ///
    /// Returns the implementation's message ("invalid digit", "number too
    /// large") when `body` does not read as a number in `radix`.
    fn parse_radix(body: &str, radix: u32) -> Result<Self, String>;
}

impl RadixParse for u64 {
    fn parse_radix(body: &str, radix: u32) -> Result<Self, String> {
        u64::from_str_radix(body, radix).map_err(|e| e.to_string())
    }
}

impl RadixParse for u128 {
    fn parse_radix(body: &str, radix: u32) -> Result<Self, String> {
        u128::from_str_radix(body, radix).map_err(|e| e.to_string())
    }
}

impl RadixParse for alloy::primitives::U256 {
    fn parse_radix(body: &str, radix: u32) -> Result<Self, String> {
        alloy::primitives::U256::from_str_radix(body, u64::from(radix)).map_err(|e| e.to_string())
    }
}

/// The strict integer body read: a bodied number in `radix` — at least one
/// ACTUAL digit.
///
/// `raw` is the text the error names; `body` is parsed AS GIVEN — the digit
/// test here never rewrites what the radix reads. ruint refuses whitespace
/// inside a body, so trimming it first would widen the domain: `"0x 1"` would
/// read as 1. The OUTER text trim belongs to the calling door, which is where a
/// padded spelling was always accepted.
///
/// This is the digit-free rule's one home, and it is wider than emptiness:
/// ruint reads `""` as zero in every radix AND skips `_` separators, answering
/// its initial zero when nothing else is left — so `""`, `"  "`, `"_"` and
/// `"0x__"` all fabricate the value zero the wire, row or declaration never
/// sent. The test is for one alphanumeric character, not for a digit the radix
/// reads: `"2"` in radix 2 is the radix's own refusal, never "carries no
/// digits". Embedded separators stay readable (`"1_0"` is ten).
fn strict_body<T: RadixParse>(raw: &str, body: &str, radix: u32) -> Result<T, HexError> {
    if !body.chars().any(|c| c.is_ascii_alphanumeric()) {
        return Err(HexError::EmptyBody(format!("{raw:?} carries no digits")));
    }
    T::parse_radix(body, radix).map_err(|e| HexError::InvalidInteger(format!("{raw:?}: {e}")))
}

/// A hex quantity (the JSON-RPC wire shape): at most one `0x`/`0X` prefix
/// ([`strip_hex_prefix`], the workspace's one prefix rule) around a bodied hex
/// body. The OUTER text trims; a door whose wire spelling never padded calls
/// [`parse_hex_body`] directly.
///
/// # Errors
///
/// [`HexError::InvalidHex`] for a second prefix, [`HexError::EmptyBody`] for
/// an empty or whitespace-only body (including the bare `"0x"`/`"0X"`
/// spellings), [`HexError::InvalidInteger`] for a body radix 16 does not read.
pub fn parse_hex_quantity<T: RadixParse>(text: &str) -> Result<T, HexError> {
    parse_hex_body(text.trim())
}

/// A hex quantity BODY parsed AS GIVEN — the caller owns any outer trim.
///
/// [`parse_hex_quantity`] is this reader over trimmed text; a door that never
/// trimmed (a wire field read verbatim, where a padded spelling was never
/// accepted) calls this instead, so routing it through the family does not
/// widen what it reads.
///
/// # Errors
///
/// [`HexError::InvalidHex`] for a second `0x`/`0X` prefix,
/// [`HexError::EmptyBody`] for a digit-free body,
/// [`HexError::InvalidInteger`] for a body radix 16 does not read.
pub fn parse_hex_body<T: RadixParse>(body: &str) -> Result<T, HexError> {
    strict_body(body, strip_hex_prefix(body)?, 16)
}

/// A decimal integer (the DB cell / declaration-document shape): a decimal body
/// with at least one digit. A `0x` prefix is not stripped — radix 10 does not
/// read it — and the OUTER text trims; a door whose field is read verbatim
/// calls [`parse_decimal_body`] directly.
///
/// # Errors
///
/// [`HexError::EmptyBody`] for a digit-free body,
/// [`HexError::InvalidInteger`] for a body radix 10 does not read.
pub fn parse_decimal_quantity<T: RadixParse>(text: &str) -> Result<T, HexError> {
    let body = text.trim();
    // `U256::from_str_radix` applies the radix to the bytes as given (its digit
    // loop refuses `x`), while `U256::from_str` strips a `0x`/`0X` prefix and
    // then answers `Ok(ZERO)` for the body it left empty — so a prefixed
    // decimal reaches zero through the `FromStr` shape, not through the radix
    // parse. A decimal door never reads a prefix, so it refuses here instead.
    if body.starts_with("0x") || body.starts_with("0X") {
        return Err(HexError::InvalidInteger(format!(
            "{text:?}: a decimal body carries no 0x prefix"
        )));
    }
    parse_decimal_body(body)
}

/// A hex digit BODY parsed AS GIVEN — no prefix handling and no trim: the
/// caller owns BOTH questions.
///
/// This is the reader for a door whose own baseline dispatch stripped at most
/// one LOWERCASE `0x` and then applied radix 16 — so an uppercase `0X`, or a
/// doubled prefix, is that door's refusal rather than a prefix this reader may
/// accept on its behalf. The digit-free rule still applies.
///
/// # Errors
///
/// [`HexError::EmptyBody`] for a digit-free body, [`HexError::InvalidInteger`]
/// for a body radix 16 does not read.
pub fn parse_hex_digits<T: RadixParse>(body: &str) -> Result<T, HexError> {
    strict_body(body, body, 16)
}

/// A decimal integer BODY parsed AS GIVEN — the caller owns any outer trim and
/// the prefix question.
///
/// [`parse_decimal_quantity`] is this reader over trimmed, prefix-refusing
/// text; a door that never trimmed (a capture field compared verbatim) calls
/// this instead, so routing it through the family does not widen what it reads.
///
/// # Errors
///
/// [`HexError::EmptyBody`] for a digit-free body,
/// [`HexError::InvalidInteger`] for a body radix 10 does not read.
pub fn parse_decimal_body<T: RadixParse>(body: &str) -> Result<T, HexError> {
    strict_body(body, body, 10)
}

/// The strict `U256::from_str` DOMAIN, parsed AS GIVEN — the family's one home
/// for "read this body the way ruint's `FromStr` did, minus the fabrications".
///
/// The prefix selects the radix exactly as ruint's `FromStr` did: `0x`/`0X` →
/// 16 (under [`strip_hex_prefix`]'s one-prefix rule), `0o`/`0O` → 8,
/// `0b`/`0B` → 2, anything else DECIMAL — so `"10"` is ten, never sixteen. The
/// caller owns any outer trim: a padded body refuses, as ruint refused it. The
/// digit-free rule ([`strict_body`]) and the radix's own digit loop own the
/// rest.
///
/// # Errors
///
/// [`HexError::InvalidHex`] for a second `0x`/`0X` prefix,
/// [`HexError::EmptyBody`] for a digit-free body, [`HexError::InvalidInteger`]
/// for a body its radix does not read.
pub fn parse_prefixed_quantity<T: RadixParse>(body: &str) -> Result<T, HexError> {
    if body.starts_with("0x") || body.starts_with("0X") {
        return parse_hex_body(body);
    }
    if let Some(digits) = body.strip_prefix("0o").or_else(|| body.strip_prefix("0O")) {
        return strict_body(body, digits, 8);
    }
    if let Some(digits) = body.strip_prefix("0b").or_else(|| body.strip_prefix("0B")) {
        return strict_body(body, digits, 2);
    }
    strict_body(body, body, 10)
}

/// A string argument's mixed shape (Python values, JSON strings): a
/// `0x`/`0X` prefix selects radix 16 under the one-prefix rule, otherwise
/// the body is decimal.
///
/// # Errors
///
/// [`HexError::InvalidHex`] for a second prefix, [`HexError::EmptyBody`] for
/// an empty or whitespace-only body (including the bare `"0x"`/`"0X"`
/// spellings), [`HexError::InvalidInteger`] for a body neither radix reads.
pub fn parse_hex_or_decimal<T: RadixParse>(text: &str) -> Result<T, HexError> {
    let trimmed = text.trim();
    if trimmed.starts_with("0x") || trimmed.starts_with("0X") {
        parse_hex_quantity(trimmed)
    } else {
        parse_decimal_quantity(trimmed)
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::decode_hex;
    use super::{parse_decimal_quantity, parse_hex_or_decimal, parse_hex_quantity};
    use alloy::primitives::U256;

    #[test]
    fn one_prefix_or_none_decodes() {
        let expected = vec![0xde, 0xad, 0xbe, 0xef];
        assert_eq!(decode_hex("0xdeadbeef").unwrap(), expected);
        assert_eq!(decode_hex("0Xdeadbeef").unwrap(), expected);
        assert_eq!(decode_hex("deadbeef").unwrap(), expected);
    }

    /// The empty-body rule, in every spelling and every shape: ruint's
    /// `from_str_radix("", radix)` answers ZERO, so `""`, `"  "`, `"0x"`
    /// and `"0X"` must refuse at the strict readers instead of landing as
    /// zero.
    #[test]
    fn an_empty_body_refuses_in_every_spelling_and_shape() {
        for text in ["", "  ", "\t\n"] {
            assert!(
                matches!(
                    parse_hex_quantity::<U256>(text),
                    Err(super::HexError::EmptyBody(_))
                ),
                "hex quantity {text:?} must refuse empty"
            );
            assert!(
                matches!(
                    parse_decimal_quantity::<U256>(text),
                    Err(super::HexError::EmptyBody(_))
                ),
                "decimal quantity {text:?} must refuse empty"
            );
            assert!(
                matches!(
                    parse_hex_or_decimal::<U256>(text),
                    Err(super::HexError::EmptyBody(_))
                ),
                "mixed quantity {text:?} must refuse empty"
            );
        }
        // The bare prefix spellings: an empty body under a prefix in the hex
        // and mixed shapes; a prefix where decimal never reads one.
        for text in ["0x", "0X", "0x  ", " 0X "] {
            assert!(parse_hex_quantity::<U256>(text).is_err(), "{text:?}");
            assert!(parse_decimal_quantity::<U256>(text).is_err(), "{text:?}");
            assert!(parse_hex_or_decimal::<U256>(text).is_err(), "{text:?}");
            assert!(parse_hex_quantity::<u64>(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn readable_bodies_still_parse_in_every_shape() {
        assert_eq!(
            parse_hex_quantity::<U256>("0xff").unwrap(),
            U256::from(255u64)
        );
        assert_eq!(
            parse_hex_quantity::<U256>("0Xff").unwrap(),
            U256::from(255u64)
        );
        assert_eq!(
            parse_hex_quantity::<U256>("ff").unwrap(),
            U256::from(255u64)
        );
        assert_eq!(
            parse_decimal_quantity::<U256>("255").unwrap(),
            U256::from(255u64)
        );
        assert_eq!(
            parse_decimal_quantity::<U256>(" 255 ").unwrap(),
            U256::from(255u64)
        );
        assert_eq!(
            parse_hex_or_decimal::<U256>("0xff").unwrap(),
            U256::from(255u64)
        );
        assert_eq!(
            parse_hex_or_decimal::<U256>("255").unwrap(),
            U256::from(255u64)
        );
        assert_eq!(
            parse_hex_or_decimal::<U256>(" 255 ").unwrap(),
            U256::from(255u64)
        );
        assert_eq!(parse_hex_quantity::<u64>("0x10").unwrap(), 16);
    }

    /// ruint SKIPS `_` separators and answers its initial zero when nothing
    /// else is left, so emptiness is not the only fabrication: `"_"`,
    /// `"__"`, `"0x_"` and `"0x__"` would all parse as ZERO at the one home.
    /// A body must carry at least one ACTUAL digit; embedded separators stay
    /// readable.
    #[test]
    fn a_digit_free_body_is_not_a_number() {
        for text in ["_", "__"] {
            for parsed in [
                parse_hex_quantity::<U256>(text),
                parse_decimal_quantity::<U256>(text),
                parse_hex_or_decimal::<U256>(text),
            ] {
                assert!(
                    matches!(parsed, Err(super::HexError::EmptyBody(_))),
                    "{text:?} is digit-free: {parsed:?}"
                );
            }
        }
        // Under a prefix only the prefix-reading shapes reach the digit test; a
        // decimal door refuses the prefix itself (never the zero it would hide).
        for text in ["0x_", "0x__"] {
            for parsed in [
                parse_hex_quantity::<U256>(text),
                parse_hex_or_decimal::<U256>(text),
            ] {
                assert!(
                    matches!(parsed, Err(super::HexError::EmptyBody(_))),
                    "hex shape {text:?} is digit-free: {parsed:?}"
                );
            }
            assert!(
                parse_decimal_quantity::<U256>(text).is_err(),
                "a decimal door refuses the prefix on {text:?}"
            );
        }
        // Embedded separators stay readable.
        assert_eq!(
            parse_decimal_quantity::<U256>("1_0").unwrap(),
            U256::from(10u64)
        );
        assert_eq!(
            parse_hex_quantity::<U256>("0xf_f").unwrap(),
            U256::from(255u64)
        );
    }

    /// The digit body is parsed UNTRIMMED. ruint refuses whitespace in a body,
    /// so trimming it before the parse silently widened the domain: `"0x 1"`
    /// and `"2 3"` read as 1 and 23. Only the OUTER text is trimmed, by the
    /// doors that keep that historical behavior.
    #[test]
    fn an_inner_space_is_not_a_trimmed_digit_body() {
        for text in ["0x 1", "0x\t1", " 0x 1 "] {
            assert!(
                parse_hex_quantity::<U256>(text).is_err(),
                "hex quantity {text:?} must refuse a body that is not digits"
            );
        }
        for text in ["2 3", "2\t3", " 2 3 "] {
            assert!(
                parse_decimal_quantity::<U256>(text).is_err(),
                "decimal quantity {text:?} must refuse a body that is not digits"
            );
            assert!(
                parse_hex_or_decimal::<U256>(text).is_err(),
                "mixed quantity {text:?} must refuse a body that is not digits"
            );
            assert!(
                parse_hex_quantity::<U256>(text).is_err(),
                "hex quantity {text:?} must refuse a body that is not digits"
            );
        }
        // The OUTER text still trims, which is what a padded door relies on.
        assert_eq!(
            parse_hex_quantity::<U256>(" 0xff ").unwrap(),
            U256::from(255u64)
        );
        assert_eq!(
            parse_decimal_quantity::<U256>(" 255 ").unwrap(),
            U256::from(255u64)
        );
    }

    #[test]
    fn a_decimal_body_does_not_read_a_prefix_and_a_second_prefix_refuses() {
        assert!(parse_decimal_quantity::<U256>("0xff").is_err());
        assert!(parse_hex_quantity::<U256>("0x0xff").is_err());
        assert!(parse_hex_or_decimal::<U256>("0x0xff").is_err());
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
