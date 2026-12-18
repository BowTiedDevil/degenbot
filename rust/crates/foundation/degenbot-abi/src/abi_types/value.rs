use crate::abi_types::type_::{AbiType, BitWidth};
use alloy::dyn_abi::DynSolValue;
use alloy::primitives::{Address, I256, U256};
use degenbot_core::errors::{AbiDecodeError, ContractError};
use std::str::FromStr;

pub(crate) fn decode_hex(hex_str: &str) -> Result<Vec<u8>, degenbot_core::hex_utils::HexError> {
    degenbot_core::hex_utils::decode_hex(hex_str)
}

/// ABI values with no Python dependency, so encode/decode is testable and
/// runnable off the GIL.
///
/// # Integer bit widths
///
/// `Uint` and `Int` carry their bit width so `to_alloy()` can produce a
/// correctly-typed `DynSolValue` with no external context. The width is a
/// multiple of 8 in `8..=256`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AbiValue {
    Address([u8; 20]),
    Bool(bool),
    FixedBytes(Vec<u8>),
    Bytes(Vec<u8>),
    Uint(U256, BitWidth),
    Int(I256, BitWidth),
    String(String),
    Array(Vec<Self>),
}

impl AbiValue {
    /// # Errors
    ///
    /// Returns `AbiDecodeError` if conversion fails (e.g., value too large).
    pub fn to_alloy(&self) -> Result<DynSolValue, AbiDecodeError> {
        match self {
            Self::Address(addr) => {
                let addr = Address::from_slice(addr);
                Ok(DynSolValue::Address(addr))
            }
            Self::Bool(b) => Ok(DynSolValue::Bool(*b)),
            Self::FixedBytes(bytes) => {
                let size = bytes.len();
                if size > 32 {
                    return Err(AbiDecodeError::UnsupportedType(format!(
                        "bytes{size} requires at most 32 bytes, got {size}"
                    )));
                }
                let mut arr = [0u8; 32];
                arr[..size].copy_from_slice(bytes);
                Ok(DynSolValue::FixedBytes(
                    alloy::primitives::FixedBytes::<32>::new(arr),
                    size,
                ))
            }
            Self::Bytes(bytes) => Ok(DynSolValue::Bytes(bytes.clone())),
            Self::String(s) => Ok(DynSolValue::String(s.clone())),
            Self::Uint(n, bits) => Ok(DynSolValue::Uint(*n, bits.get())),
            Self::Int(n, bits) => Ok(DynSolValue::Int(*n, bits.get())),
            Self::Array(values) => {
                let alloy_values: Result<Vec<_>, _> = values.iter().map(Self::to_alloy).collect();
                Ok(DynSolValue::Array(alloy_values?))
            }
        }
    }

    /// # Errors
    ///
    /// Returns `AbiDecodeError` if the alloy type is unsupported.
    pub fn from_alloy(value: DynSolValue) -> Result<Self, AbiDecodeError> {
        match value {
            DynSolValue::Address(addr) => Ok(Self::Address(addr.into())),
            DynSolValue::Bool(b) => Ok(Self::Bool(b)),
            DynSolValue::Uint(u, bits) => BitWidth::new(bits)
                .map(|width| Self::Uint(u, width))
                .ok_or_else(|| {
                    AbiDecodeError::UnsupportedType(format!(
                        "invalid integer bit width {bits}; expected 8-256 in multiples of 8"
                    ))
                }),
            DynSolValue::Int(i, bits) => BitWidth::new(bits)
                .map(|width| Self::Int(i, width))
                .ok_or_else(|| {
                    AbiDecodeError::UnsupportedType(format!(
                        "invalid integer bit width {bits}; expected 8-256 in multiples of 8"
                    ))
                }),
            DynSolValue::FixedBytes(fb, size) => Ok(Self::FixedBytes(fb[..size].to_vec())),
            DynSolValue::Bytes(b) => Ok(Self::Bytes(b)),
            DynSolValue::String(s) => Ok(Self::String(s)),
            DynSolValue::Array(arr) | DynSolValue::FixedArray(arr) => {
                let values: Result<Vec<Self>, _> = arr.into_iter().map(Self::from_alloy).collect();
                Ok(Self::Array(values?))
            }
            DynSolValue::Tuple(vals) => {
                let values: Result<Vec<Self>, _> = vals.into_iter().map(Self::from_alloy).collect();
                Ok(Self::Array(values?))
            }
            DynSolValue::Function(_) => Err(AbiDecodeError::UnsupportedType(
                "function type not supported".to_string(),
            )),
        }
    }

    /// String arguments arrive untyped from Python, so the expected `abi_type`
    /// is what gives them a shape (`degenbot_rpc::contract` is the entry point).
    ///
    /// # Errors
    ///
    /// Returns `ContractError` if the string cannot be parsed for the given type.
    pub fn from_str_arg(abi_type: &AbiType, arg: &str) -> Result<Self, ContractError> {
        let trimmed = arg.trim();
        match abi_type {
            AbiType::Address => {
                let addr =
                    Address::from_str(trimmed).map_err(|_| ContractError::InvalidAddress {
                        address: trimmed.to_string(),
                        reason: "Invalid address format".to_string(),
                    })?;
                Ok(Self::Address(addr.into()))
            }
            AbiType::Bool => match trimmed.to_lowercase().as_str() {
                "true" | "1" => Ok(Self::Bool(true)),
                "false" | "0" => Ok(Self::Bool(false)),
                _ => Err(ContractError::InvalidAbi {
                    message: format!(
                        "Invalid bool value '{arg}': expected 'true', 'false', '1', or '0'"
                    ),
                }),
            },
            AbiType::Uint(bits) => {
                let uint_val = parse_uint256_with_hex_prefix(trimmed).map_err(|e| {
                    ContractError::InvalidAbi {
                        message: format!("Invalid uint value '{arg}': {e}"),
                    }
                })?;
                let max = max_uint_for_bits(bits.get());
                if uint_val > max {
                    return Err(ContractError::InvalidAbi {
                        message: format!(
                            "Value '{arg}' is out of range for uint{bits}: must be bounded between [0, {max}]"
                        ),
                    });
                }
                Ok(Self::Uint(uint_val, *bits))
            }
            AbiType::Int(bits) => {
                let int_val = parse_int256_with_hex_prefix(trimmed).map_err(|e| {
                    ContractError::InvalidAbi {
                        message: format!("Invalid int value '{arg}': {e}"),
                    }
                })?;
                let (min, max) = int_bounds_for_bits(bits.get());
                if int_val < min || int_val > max {
                    return Err(ContractError::InvalidAbi {
                        message: format!(
                            "Value '{arg}' is out of range for int{bits}: must be bounded between [{min}, {max}]"
                        ),
                    });
                }
                Ok(Self::Int(int_val, *bits))
            }
            AbiType::FixedBytes(size) => {
                let bytes = decode_hex(trimmed).map_err(|_| ContractError::InvalidAbi {
                    message: format!("Invalid hex value for bytes{size}: {arg}"),
                })?;
                if bytes.len() != *size {
                    return Err(ContractError::InvalidAbi {
                        message: format!(
                            "bytes{size} requires exactly {size} bytes, got {}",
                            bytes.len()
                        ),
                    });
                }
                Ok(Self::FixedBytes(bytes))
            }
            AbiType::Bytes => {
                let bytes = decode_hex(trimmed).map_err(|_| ContractError::InvalidAbi {
                    message: format!("Invalid hex value for bytes: {arg}"),
                })?;
                Ok(Self::Bytes(bytes))
            }
            AbiType::String => Ok(Self::String(trimmed.to_string())),
            AbiType::Array(element_type) => {
                let elements = parse_json_array(trimmed)?;
                let values: Result<Vec<_>, _> = elements
                    .iter()
                    .map(|elem| Self::from_str_arg(element_type, elem))
                    .collect();
                Ok(Self::Array(values?))
            }
            AbiType::FixedArray(element_type, size) => {
                let elements = parse_json_array(trimmed)?;
                if elements.len() != *size {
                    return Err(ContractError::InvalidAbi {
                        message: format!(
                            "Fixed array of size {size} requires exactly {size} elements, got {}",
                            elements.len()
                        ),
                    });
                }
                let values: Result<Vec<_>, _> = elements
                    .iter()
                    .map(|elem| Self::from_str_arg(element_type, elem))
                    .collect();
                Ok(Self::Array(values?))
            }
            AbiType::Tuple(_) => Err(ContractError::InvalidAbi {
                message: "tuple types are not supported as string arguments".to_string(),
            }),
        }
    }

    /// String form handed back to Python by `degenbot_rpc::contract`.
    #[must_use]
    pub fn to_contract_string(&self) -> String {
        match self {
            Self::Address(addr) => format!("0x{}", alloy::hex::encode(addr)),
            Self::Bool(b) => b.to_string(),
            Self::FixedBytes(bytes) | Self::Bytes(bytes) => {
                format!("0x{}", alloy::hex::encode(bytes))
            }
            Self::Uint(n, _) => n.to_string(),
            Self::Int(n, _) => n.to_string(),
            Self::String(s) => s.clone(),
            Self::Array(values) => {
                let elements: Vec<String> = values.iter().map(Self::to_contract_string).collect();
                format!("[{}]", elements.join(", "))
            }
        }
    }
}

/// Largest magnitude representable by a `uint<bits>` target.
pub(crate) fn max_uint_for_bits(bits: usize) -> U256 {
    if bits >= 256 {
        U256::MAX
    } else if bits == 0 {
        U256::ZERO
    } else {
        (U256::from(1u8) << bits) - U256::from(1u8)
    }
}

/// Inclusive `(min, max)` bounds for an `int<bits>` target.
pub(crate) fn int_bounds_for_bits(bits: usize) -> (I256, I256) {
    if bits >= 256 {
        (I256::MIN, I256::MAX)
    } else if bits == 0 {
        (I256::ZERO, I256::ZERO)
    } else {
        let half = I256::from_raw(U256::from(1u8) << (bits - 1));
        (-half, half - I256::from_raw(U256::from(1u8)))
    }
}

pub(crate) fn parse_uint256_with_hex_prefix(s: &str) -> Result<U256, ParseIntError> {
    // One strict read (degenbot_core::hex_utils): a 0x/0X prefix selects
    // radix 16 under the one-prefix rule, otherwise radix 10, and an empty or
    // whitespace-only body refuses — ruint reads "" as zero in every radix.
    degenbot_core::hex_utils::parse_hex_or_decimal(s).map_err(|_| {
        if s.trim_start().starts_with("0x") || s.trim_start().starts_with("0X") {
            ParseIntError::InvalidHex
        } else {
            ParseIntError::InvalidDecimal
        }
    })
}

/// Parse an int256 body from a string: an optional sign immediately followed by
/// digits, in ruint's `FromStr` domain (`0x` hex, `0o` octal, `0b` binary, else
/// decimal).
///
/// The post-sign body reads through the family's ONE home for that domain
/// (`degenbot_core::hex_utils::parse_prefixed_quantity`) — no second hand-rolled
/// prefix dispatch lives here — which also refuses the digit-free bodies ruint
/// answered as zero. The sign and the `I256` range checks stay this door's: a
/// positive magnitude above `I256::MAX` (2^255 - 1) and a negative one below
/// `I256::MIN` (-2^255) are refused, and `-2^255` is the one magnitude whose
/// negation the two's complement holds.
pub(crate) fn parse_int256_with_hex_prefix(s: &str) -> Result<I256, ParseIntError> {
    let s = s.trim();
    let (negative, body) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };

    // Parsed AS GIVEN: the sign must be followed immediately by digits, so a
    // re-trim here would read "- 1" as -1.
    let abs = degenbot_core::hex_utils::parse_prefixed_quantity::<U256>(body).map_err(|_| {
        if body.starts_with("0x") || body.starts_with("0X") {
            ParseIntError::InvalidHex
        } else {
            ParseIntError::InvalidDecimal
        }
    })?;

    let max_positive = (U256::from(1u8) << 255) - U256::from(1u8);
    let out_of_range = || {
        if body.starts_with("0x") || body.starts_with("0X") {
            ParseIntError::InvalidHex
        } else {
            ParseIntError::InvalidDecimal
        }
    };
    if negative {
        let min_abs = U256::from(1u8) << 255;
        if abs > min_abs {
            return Err(out_of_range());
        }
        Ok(I256::from_raw(abs).wrapping_neg())
    } else {
        if abs > max_positive {
            return Err(out_of_range());
        }
        Ok(I256::from_raw(abs))
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum ParseIntError {
    #[error("invalid hex format")]
    InvalidHex,
    #[error("invalid decimal format")]
    InvalidDecimal,
}

fn parse_json_array(input: &str) -> Result<Vec<String>, ContractError> {
    let trimmed = input.trim();

    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return Err(ContractError::InvalidAbi {
            message: format!("Array value must be enclosed in square brackets, got: '{input}'"),
        });
    }

    let content = &trimmed[1..trimmed.len() - 1];
    let content = content.trim();

    if content.is_empty() {
        return Ok(Vec::new());
    }

    let mut elements = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    let mut in_string = false;
    let mut escape_next = false;

    for (i, c) in content.char_indices() {
        if in_string {
            if escape_next {
                escape_next = false;
                continue;
            }
            if c == '\\' {
                escape_next = true;
                continue;
            }
            if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '[' => depth += 1,
            ']' => {
                if depth == 0 {
                    return Err(ContractError::InvalidAbi {
                        message: format!("Unmatched ']' in array value: '{input}'"),
                    });
                }
                depth -= 1;
            }
            ',' if depth == 0 => {
                let element = strip_quotes(content[start..i].trim());
                if !element.is_empty() {
                    elements.push(element);
                }
                start = i + 1;
            }
            _ => {} // ExpectedAbsent: any other char is part of an array element.
        }
    }

    if in_string {
        return Err(ContractError::InvalidAbi {
            message: format!("Unterminated string in array value: '{input}'"),
        });
    }

    let last_element = strip_quotes(content[start..].trim());
    if !last_element.is_empty() {
        elements.push(last_element);
    }

    Ok(elements)
}

fn strip_quotes(s: &str) -> String {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        let mut result = String::with_capacity(inner.len());
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.peek().copied() {
                    Some('"') => result.push('"'),
                    Some('\\') => result.push('\\'),
                    Some('n') => result.push('\n'),
                    Some('t') => result.push('\t'),
                    Some('/') => result.push('/'),
                    _ => {
                        // Unknown escape: keep the backslash
                        result.push('\\');
                        continue;
                    }
                }
                chars.next();
            } else {
                result.push(c);
            }
        }
        result
    } else {
        s.to_string()
    }
}

#[cfg(test)]
#[expect(clippy::panic, clippy::unwrap_used, clippy::expect_used)]
mod tests {

    use super::*;
    use crate::abi_types::type_::BitWidth;

    #[test]
    fn from_alloy_rejects_invalid_integer_bit_widths() {
        for bits in [0, 7, 264] {
            assert!(AbiValue::from_alloy(DynSolValue::Uint(U256::ZERO, bits)).is_err());
            assert!(AbiValue::from_alloy(DynSolValue::Int(I256::ZERO, bits)).is_err());
        }
    }

    #[test]
    fn test_parse_int256_large_positive_hex() {
        let max_hex = "0x7FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF";
        let result = parse_int256_with_hex_prefix(max_hex);

        assert!(result.is_ok(), "Should parse successfully: {result:?}");
        let parsed = result.unwrap();

        assert!(
            parsed > I256::ZERO,
            "I256::MAX should be positive, but got {parsed}"
        );
        assert_eq!(parsed, I256::MAX);
    }

    #[test]
    fn test_parse_int256_edge_case_near_sign_bit() {
        let val_hex = "0x4000000000000000000000000000000000000000000000000000000000000000";
        let result = parse_int256_with_hex_prefix(val_hex);

        assert!(result.is_ok(), "Should parse successfully");
        let parsed = result.unwrap();

        assert!(
            parsed > I256::ZERO,
            "Value 2^254 should be positive, but got {parsed}"
        );

        let expected = I256::try_from(U256::from(1u8) << 254).unwrap();
        assert_eq!(parsed, expected);
    }

    #[test]
    fn test_parse_int256_hex_out_of_range_positive_fails() {
        let too_large = "0x8000000000000000000000000000000000000000000000000000000000000000";
        let result = parse_int256_with_hex_prefix(too_large);

        assert!(
            result.is_err(),
            "Hex value 2^255 should be out of range for positive int256"
        );
    }

    #[test]
    fn test_parse_int256_negative_hex_roundtrip() {
        let negative_hex = "-0x1";
        let result = parse_int256_with_hex_prefix(negative_hex).unwrap();
        assert_eq!(result, I256::MINUS_ONE);
    }

    #[test]
    fn test_parse_int256_max_hex() {
        let max_hex = "0x7FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF";
        let result = parse_int256_with_hex_prefix(max_hex).unwrap();
        assert_eq!(result, I256::MAX);
    }

    #[test]
    fn test_parse_int256_min_hex() {
        let min_hex = "-0x8000000000000000000000000000000000000000000000000000000000000000";
        let result = parse_int256_with_hex_prefix(min_hex).unwrap();
        assert_eq!(result, I256::MIN);
    }

    #[test]
    fn test_parse_uint256_max() {
        let max_hex = "0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF";
        let result = parse_uint256_with_hex_prefix(max_hex).unwrap();
        assert_eq!(result, U256::MAX);
    }

    #[test]
    fn test_parse_uint256_overflow_fails() {
        let overflow = "0x10000000000000000000000000000000000000000000000000000000000000000";
        let result = parse_uint256_with_hex_prefix(overflow);
        assert!(result.is_err(), "U256 overflow should be rejected");
    }

    #[test]
    fn test_parse_uint256_max_decimal() {
        let max_decimal =
            "115792089237316195423570985008687907853269984665640564039457584007913129639935";
        let result = parse_uint256_with_hex_prefix(max_decimal).unwrap();
        assert_eq!(result, U256::MAX);
    }

    #[test]
    fn test_int256_min_from_str_arg() {
        let min_val =
            "-57896044618658097711785492504343953926634992332820282019728792003956564819968";
        let result = AbiValue::from_str_arg(&AbiType::Int(BitWidth::BITS_256), min_val).unwrap();
        match result {
            AbiValue::Int(n, bits) => {
                assert_eq!(n, I256::MIN);
                assert_eq!(bits, BitWidth::BITS_256);
            }
            _ => panic!("Expected Int variant"),
        }
    }

    #[test]
    fn test_int256_min_hex_from_str_arg() {
        let min_hex = "-0x8000000000000000000000000000000000000000000000000000000000000000";
        let result = AbiValue::from_str_arg(&AbiType::Int(BitWidth::BITS_256), min_hex).unwrap();
        match result {
            AbiValue::Int(n, bits) => {
                assert_eq!(n, I256::MIN);
                assert_eq!(bits, BitWidth::BITS_256);
            }
            _ => panic!("Expected Int variant"),
        }
    }

    #[test]
    fn test_uint256_max_from_str_arg() {
        let max_hex = "0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF";
        let result = AbiValue::from_str_arg(&AbiType::Uint(BitWidth::BITS_256), max_hex).unwrap();
        match result {
            AbiValue::Uint(n, bits) => {
                assert_eq!(n, U256::MAX);
                assert_eq!(bits, BitWidth::BITS_256);
            }
            _ => panic!("Expected Uint variant"),
        }
    }

    #[test]
    fn test_abi_value_stores_bit_width() {
        let u8_val = AbiValue::from_str_arg(&AbiType::Uint(BitWidth::BITS_8), "255").unwrap();
        match u8_val {
            AbiValue::Uint(n, bits) => {
                assert_eq!(n, U256::from(255u64));
                assert_eq!(bits, BitWidth::BITS_8);
            }
            _ => panic!("Expected Uint variant"),
        }

        let u128_val =
            AbiValue::from_str_arg(&AbiType::Uint(BitWidth::new(128).unwrap()), "42").unwrap();
        match u128_val {
            AbiValue::Uint(n, bits) => {
                assert_eq!(n, U256::from(42u64));
                assert_eq!(bits, BitWidth::new(128).unwrap());
            }
            _ => panic!("Expected Uint variant"),
        }
    }

    #[test]
    fn test_bool_true_values() {
        for val in ["true", "True", "TRUE", "1"] {
            let result = AbiValue::from_str_arg(&AbiType::Bool, val).unwrap();
            assert_eq!(result, AbiValue::Bool(true), "'{val}' should parse as true");
        }
    }

    #[test]
    fn test_bool_false_values() {
        for val in ["false", "False", "FALSE", "0"] {
            let result = AbiValue::from_str_arg(&AbiType::Bool, val).unwrap();
            assert_eq!(
                result,
                AbiValue::Bool(false),
                "'{val}' should parse as false"
            );
        }
    }

    #[test]
    fn test_bool_invalid_values() {
        for val in ["yes", "no", "ture", "flase", "2", "-1", ""] {
            let result = AbiValue::from_str_arg(&AbiType::Bool, val);
            assert!(
                result.is_err(),
                "'{val}' should be rejected as invalid bool"
            );
        }
    }

    #[test]
    fn test_parse_json_array_quoted_strings() {
        let result = AbiValue::from_str_arg(
            &AbiType::Array(Box::new(AbiType::String)),
            "[\"hello\", \"world\"]",
        )
        .expect("should parse quoted string array");
        match result {
            AbiValue::Array(arr) => {
                assert_eq!(arr.len(), 2);
                assert_eq!(arr[0], AbiValue::String("hello".to_string()));
                assert_eq!(arr[1], AbiValue::String("world".to_string()));
            }
            _ => panic!("Expected Array variant"),
        }
    }

    #[test]
    fn test_parse_json_array_unquoted_strings() {
        let result = AbiValue::from_str_arg(
            &AbiType::Array(Box::new(AbiType::Uint(BitWidth::BITS_256))),
            "[1, 2, 3]",
        )
        .expect("should parse unquoted uint array");
        match result {
            AbiValue::Array(arr) => {
                assert_eq!(arr.len(), 3);
            }
            _ => panic!("Expected Array variant"),
        }
    }

    #[test]
    fn test_parse_json_array_single_quoted_string() {
        let input = "[\"hello\"]";
        let result = AbiValue::from_str_arg(&AbiType::Array(Box::new(AbiType::String)), input)
            .expect("should parse single-element quoted string array");
        match result {
            AbiValue::Array(arr) => {
                assert_eq!(arr.len(), 1);
                assert_eq!(arr[0], AbiValue::String("hello".to_string()));
            }
            _ => panic!("Expected Array variant"),
        }
    }

    #[test]
    fn test_parse_json_array_escaped_quotes() {
        let input = "[\"he\\\"llo\"]";
        let result = AbiValue::from_str_arg(&AbiType::Array(Box::new(AbiType::String)), input)
            .expect("should parse string with escaped quotes");
        match result {
            AbiValue::Array(arr) => {
                assert_eq!(arr.len(), 1);
                assert_eq!(arr[0], AbiValue::String("he\"llo".to_string()));
            }
            _ => panic!("Expected Array variant"),
        }
    }

    #[test]
    fn test_parse_json_array_unmatched_bracket_errors() {
        let result = AbiValue::from_str_arg(
            &AbiType::Array(Box::new(AbiType::Uint(BitWidth::BITS_256))),
            "[foo]bar]",
        );
        assert!(
            result.is_err(),
            "Should reject unmatched ']' in array value"
        );
    }

    #[test]
    fn test_parse_json_array_string_with_bracket_inside() {
        let input = "[\"hello]\"]";
        let result = AbiValue::from_str_arg(&AbiType::Array(Box::new(AbiType::String)), input);
        assert!(
            result.is_ok(),
            "String containing ] inside quotes should still parse: {result:?}"
        );
        if let Ok(AbiValue::Array(arr)) = result {
            assert_eq!(arr.len(), 1);
            match &arr[0] {
                AbiValue::String(s) => assert_eq!(s, "hello]"),
                _ => panic!("Expected String variant"),
            }
        }
    }

    #[test]
    fn test_parse_json_array_mixed_quoted_and_unquoted() {
        let addr1 = "0x742d35Cc6634C0532925a3b8D4C9db96590d6B75";
        let input = format!("[\"{addr1}\"]");
        let result = AbiValue::from_str_arg(&AbiType::Array(Box::new(AbiType::Address)), &input)
            .expect("should parse quoted address array");
        match result {
            AbiValue::Array(arr) => {
                assert_eq!(arr.len(), 1);
            }
            _ => panic!("Expected Array variant"),
        }
    }
}

// ---------------------------------------------------------------------------
// Property-based tests for parse_int256_with_hex_prefix
// ---------------------------------------------------------------------------

#[cfg(test)]
mod proptests {
    #![expect(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::tuple_array_conversions
    )]

    use super::*;
    use proptest::prelude::*;

    /// Generate a U256 that exercises the Int256 sign-bit boundary at 2^255.
    /// Produces values concentrated near 0, near 2^255-1 (max positive),
    /// near 2^255 (min negative), and near 2^256-1 (max U256).
    fn arb_u256_near_sign_bit() -> impl Strategy<Value = U256> {
        prop_oneof![
            (any::<u64>()).prop_map(|lo| U256::from(lo)),
            (any::<u64>(), any::<u64>(), any::<u64>()).prop_map(|(b, c, d)| U256::from_limbs([
                0x7FFF_FFFF_FFFF_FFFF,
                b,
                c,
                d
            ])),
            (any::<u64>(), any::<u64>(), any::<u64>()).prop_map(|(b, c, d)| U256::from_limbs([
                0x8000_0000_0000_0000,
                b,
                c,
                d
            ])),
            (any::<u64>(), any::<u64>(), any::<u64>()).prop_map(|(b, c, d)| U256::from_limbs([
                0xFFFF_FFFF_FFFF_FFFF,
                b,
                c,
                d
            ])),
            (any::<u64>(), any::<u64>(), any::<u64>(), any::<u64>())
                .prop_map(|(a, b, c, d)| U256::from_limbs([a, b, c, d])),
        ]
    }

    proptest! {
        #[test]
        fn int256_hex_sign_bit_boundary(v in arb_u256_near_sign_bit()) {
            let hex = format!("0x{v:x}");
            let result = parse_int256_with_hex_prefix(&hex);
            let max_positive = (U256::from(1u8) << 255) - U256::from(1u8);
            if v <= max_positive {
                let parsed = result.expect("valid positive should parse");
                assert!(parsed >= I256::ZERO);
                assert_eq!(I256::from_raw(v), parsed, "value mismatch");
            } else if v == U256::from(1u8) << 255 {
                assert!(result.is_err(), "2^255 as positive should be rejected");
            } else {
                assert!(result.is_err(), "overflow value should be rejected");
            }
        }

        #[test]
        fn int256_hex_negative_roundtrip(v in arb_u256_near_sign_bit()) {
            let min_abs = U256::from(1u8) << 255; // |I256::MIN| = 2^255
            let _max_positive = min_abs - U256::from(1u8); // 2^255 - 1
            let hex = format!("-0x{v:x}");
            let result = parse_int256_with_hex_prefix(&hex);

            match v.cmp(&min_abs) {
                std::cmp::Ordering::Equal => {
                    let parsed = result.expect("I256::MIN should parse");
                    assert_eq!(parsed, I256::MIN);
                }
                std::cmp::Ordering::Greater => {
                    assert!(result.is_err(), "overflow negative should be rejected");
                }
                std::cmp::Ordering::Less => {
                    let parsed = result.expect("valid negative should parse");
                    assert!(parsed < I256::ZERO);
                    let expected = I256::from_raw(v).wrapping_neg();
                    assert_eq!(parsed, expected);
                }
            }
        }

        #[test]
        fn int256_zero_variants(prefix in 0u8..3u8) {
            let s = match prefix % 3 {
                0 => "0x0",
                1 => "0X0",
                _ => "0",
            };
            let result = parse_int256_with_hex_prefix(s).unwrap();
            assert_eq!(result, I256::ZERO);
        }
    }

    /// The empty-body family at the uint256 door: ruint reads "", "  ", "0x"
    /// and "0X" as zero in every radix, so every spelling refuses instead of
    /// fabricating Uint(0).
    #[test]
    fn empty_uint256_arg_refuses_in_every_spelling() {
        for text in ["", "  ", "0x", "0X", "0x  ", " 0X "] {
            assert!(
                parse_uint256_with_hex_prefix(text).is_err(),
                "uint256 {text:?} must refuse an empty body"
            );
            assert!(
                AbiValue::from_str_arg(&AbiType::Uint(BitWidth::BITS_256), text).is_err(),
                "from_str_arg uint256 {text:?} must refuse an empty body"
            );
        }
        // The readable neighbors still parse.
        assert_eq!(
            parse_uint256_with_hex_prefix("0xff").unwrap(),
            U256::from(255u64)
        );
        assert_eq!(
            parse_uint256_with_hex_prefix("255").unwrap(),
            U256::from(255u64)
        );
    }

    /// The empty-body family at the int256 door's DECIMAL arms: `I256::from_str`
    /// strips the sign and hands the digit body to ruint's `FromStr`, which
    /// reads "" as zero in every radix — so `""`, `"  "` and `"-"` (a sign
    /// with no digits) refuse instead of fabricating `Int(0)`.
    #[test]
    fn empty_int256_decimal_refuses_in_every_spelling() {
        for text in ["", "  ", "\t\n", "-", "+", "-  ", "-\t"] {
            assert!(
                parse_int256_with_hex_prefix(text).is_err(),
                "int256 {text:?} must refuse an empty body"
            );
            assert!(
                AbiValue::from_str_arg(&AbiType::Int(BitWidth::BITS_256), text).is_err(),
                "from_str_arg int256 {text:?} must refuse an empty body"
            );
        }
        // The readable neighbors still parse, sign included.
        assert_eq!(
            parse_int256_with_hex_prefix("255").unwrap(),
            I256::try_from(255i64).unwrap()
        );
        assert_eq!(
            parse_int256_with_hex_prefix("-255").unwrap(),
            I256::try_from(-255i64).unwrap()
        );
        assert_eq!(
            parse_int256_with_hex_prefix("+255").unwrap(),
            I256::try_from(255i64).unwrap()
        );
    }

    /// The int256 door's domain: an optional sign immediately followed by
    /// digits, with ruint's prefix dispatch (`0x` hex, `0o` octal, `0b`
    /// binary, otherwise decimal). A sign is never re-trimmed: `"- 1"` and
    /// `"+ 1"` refuse.
    #[test]
    fn the_int256_door_keeps_its_sign_and_prefix_domain() {
        let signed = |value: i64| I256::try_from(value).expect("an i64 fits an I256");
        for (text, expected) in [
            ("0x1", signed(1)),
            ("+0x1", signed(1)),
            ("0b1", signed(1)),
            ("-0b1", signed(-1)),
            ("0o7", signed(7)),
            ("+0o7", signed(7)),
            ("-0o7", signed(-7)),
            ("-0x1", signed(-1)),
            ("1_0", signed(10)),
            ("-1_0", signed(-10)),
        ] {
            assert_eq!(
                parse_int256_with_hex_prefix(text).expect("a readable body parses"),
                expected,
                "{text:?}"
            );
        }

        // A sign that is not immediately followed by digits is not a number: the
        // post-sign body is parsed as given, never re-trimmed.
        for text in ["- 1", "+ 1", "-_", "+_", "- 0x1", "+ 0x1"] {
            assert!(
                parse_int256_with_hex_prefix(text).is_err(),
                "{text:?} must refuse a sign that is not followed by digits"
            );
        }

        // The boundary spellings of the decimal arm.
        assert_eq!(
            parse_int256_with_hex_prefix(
                "-57896044618658097711785492504343953926634992332820282019728792003956564819968"
            )
            .expect("I256::MIN"),
            I256::MIN
        );
        assert_eq!(
            parse_int256_with_hex_prefix(
                "57896044618658097711785492504343953926634992332820282019728792003956564819967"
            )
            .expect("I256::MAX"),
            I256::MAX
        );
    }

    /// The same refusal at the int256 door's hex arms: "-0x" and "0x" with no
    /// digits must not fabricate I256 zero.
    #[test]
    fn empty_int256_hex_refuses_in_every_spelling() {
        for text in ["-0x", "-0X", "-0x  ", "0x", "0X", "0x  ", " 0X "] {
            assert!(
                parse_int256_with_hex_prefix(text).is_err(),
                "int256 {text:?} must refuse an empty body"
            );
        }
    }
}
