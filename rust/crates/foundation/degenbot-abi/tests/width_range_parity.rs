//! Rust-vs-`eth_abi` parity for narrow integer width boundaries.
//!
//! The oracle outcomes below were captured from `eth_abi` 6.0.0 through
//! `just py`: `encode(["uint8"], [255])` succeeds while `256` and `-1`
//! raise `ValueOutOfBounds`; `encode(["int8"], [127])` and `-128` succeed
//! while `128` and `-129` raise; `encode(["uint16"], [65535])` succeeds
//! while `65536` and `-1` raise. A narrow width must refuse an out-of-range
//! magnitude on both Rust entry points, never truncate it.

use alloy::primitives::{I256, U256};
use degenbot_abi::abi_types::type_::{AbiType, BitWidth};
use degenbot_abi::abi_types::value::AbiValue;
use degenbot_abi::encoder::encode_for_types;
use degenbot_core::errors::{AbiDecodeError, ContractError};

fn i256(value: i64) -> I256 {
    let magnitude = U256::from(value.unsigned_abs());
    if value < 0 {
        -I256::from_raw(magnitude)
    } else {
        I256::from_raw(magnitude)
    }
}

fn padded_word(hex_without_prefix: &str) -> String {
    format!("{hex_without_prefix:0>64}")
}

fn assert_encode_out_of_range(ty: &AbiType, value: &AbiValue, label: &str) {
    let encoded = encode_for_types(std::slice::from_ref(ty), std::slice::from_ref(value));
    assert!(
        matches!(
            &encoded,
            Err(AbiDecodeError::UnsupportedType(reason)) if reason.contains("out of range")
        ),
        "eth_abi refuses {label}; Rust returned {encoded:?}"
    );
}

fn assert_encode_refused(ty: &AbiType, value: &AbiValue, label: &str) {
    let encoded = encode_for_types(std::slice::from_ref(ty), std::slice::from_ref(value));
    assert!(
        encoded.is_err(),
        "eth_abi refuses {label}; Rust returned {encoded:?}"
    );
}

fn assert_encode_word(
    ty: &AbiType,
    value: &AbiValue,
    expected: &str,
    label: &str,
) -> Result<(), String> {
    let encoded = encode_for_types(std::slice::from_ref(ty), std::slice::from_ref(value))
        .map_err(|err| format!("eth_abi accepts {label}; Rust refused: {err}"))?;
    let actual = alloy::hex::encode(&encoded);
    if actual != expected {
        return Err(format!(
            "eth_abi encoding mismatch for {label}: expected {expected}, got {actual}"
        ));
    }
    Ok(())
}

fn assert_parse_refused_out_of_range(ty: &AbiType, arg: &str, label: &str) {
    let parsed = AbiValue::from_str_arg(ty, arg);
    assert!(
        matches!(
            &parsed,
            Err(ContractError::InvalidAbi { message }) if message.contains("out of range")
        ),
        "eth_abi refuses {label}; Rust returned {parsed:?}"
    );
}

#[test]
fn uint8_boundaries_match_eth_abi() -> Result<(), String> {
    let ty = AbiType::Uint(BitWidth::BITS_8);

    for (arg, value) in [("0", 0u64), ("255", 255u64)] {
        let parsed = AbiValue::from_str_arg(&ty, arg)
            .map_err(|err| format!("eth_abi accepts uint8 {arg}; Rust refused: {err}"))?;
        let expected = AbiValue::Uint(U256::from(value), BitWidth::BITS_8);
        if parsed != expected {
            return Err(format!(
                "eth_abi parses uint8 {arg} as {expected:?}; Rust returned {parsed:?}"
            ));
        }
        assert_encode_word(
            &ty,
            &parsed,
            &padded_word(&format!("{value:x}")),
            &format!("uint8 {arg}"),
        )?;
    }

    assert_parse_refused_out_of_range(&ty, "256", "uint8 256");
    if AbiValue::from_str_arg(&ty, "-1").is_ok() {
        return Err("eth_abi refuses uint8 -1; Rust accepted it".to_string());
    }

    // The value's own declared width is not trusted: the target width decides.
    assert_encode_out_of_range(
        &ty,
        &AbiValue::Uint(U256::from(300u64), BitWidth::BITS_8),
        "uint8 300",
    );
    assert_encode_out_of_range(
        &ty,
        &AbiValue::Uint(U256::from(256u64), BitWidth::BITS_256),
        "uint8 256 carrying a uint256 width",
    );
    assert_encode_refused(
        &ty,
        &AbiValue::Int(I256::MINUS_ONE, BitWidth::BITS_8),
        "uint8 -1",
    );
    Ok(())
}

#[test]
fn int8_boundaries_match_eth_abi() -> Result<(), String> {
    let ty = AbiType::Int(BitWidth::BITS_8);

    for (arg, value, word) in [("-128", i256(-128), "ff80"), ("127", i256(127), "007f")] {
        let parsed = AbiValue::from_str_arg(&ty, arg)
            .map_err(|err| format!("eth_abi accepts int8 {arg}; Rust refused: {err}"))?;
        let expected = AbiValue::Int(value, BitWidth::BITS_8);
        if parsed != expected {
            return Err(format!(
                "eth_abi parses int8 {arg} as {expected:?}; Rust returned {parsed:?}"
            ));
        }
        let sign_extended = if value < I256::ZERO {
            format!("{}{word}", "f".repeat(60))
        } else {
            padded_word(word)
        };
        assert_encode_word(&ty, &parsed, &sign_extended, &format!("int8 {arg}"))?;
    }

    assert_parse_refused_out_of_range(&ty, "128", "int8 128");
    assert_parse_refused_out_of_range(&ty, "-129", "int8 -129");

    assert_encode_out_of_range(&ty, &AbiValue::Int(i256(128), BitWidth::BITS_8), "int8 128");
    assert_encode_out_of_range(
        &ty,
        &AbiValue::Int(i256(-129), BitWidth::BITS_8),
        "int8 -129",
    );
    // Positive integers coerced into a signed target share the same bounds.
    assert_encode_word(
        &ty,
        &AbiValue::Uint(U256::from(127u64), BitWidth::BITS_256),
        &padded_word("7f"),
        "uint 127 coerced to int8",
    )?;
    assert_encode_out_of_range(
        &ty,
        &AbiValue::Uint(U256::from(128u64), BitWidth::BITS_256),
        "uint 128 coerced to int8",
    );
    Ok(())
}

#[test]
fn uint16_boundaries_match_eth_abi() -> Result<(), String> {
    let width16 = BitWidth::new(16).ok_or_else(|| "16 is a legal bit width".to_string())?;
    let ty = AbiType::Uint(width16);

    for (arg, value) in [("0", 0u64), ("65535", 65535u64)] {
        let parsed = AbiValue::from_str_arg(&ty, arg)
            .map_err(|err| format!("eth_abi accepts uint16 {arg}; Rust refused: {err}"))?;
        let expected = AbiValue::Uint(U256::from(value), width16);
        if parsed != expected {
            return Err(format!(
                "eth_abi parses uint16 {arg} as {expected:?}; Rust returned {parsed:?}"
            ));
        }
        assert_encode_word(
            &ty,
            &parsed,
            &padded_word(&format!("{value:04x}")),
            &format!("uint16 {arg}"),
        )?;
    }

    assert_parse_refused_out_of_range(&ty, "65536", "uint16 65536");
    if AbiValue::from_str_arg(&ty, "-1").is_ok() {
        return Err("eth_abi refuses uint16 -1; Rust accepted it".to_string());
    }

    assert_encode_out_of_range(
        &ty,
        &AbiValue::Uint(U256::from(65_536u64), width16),
        "uint16 65536",
    );
    assert_encode_out_of_range(
        &ty,
        &AbiValue::Int(i256(65_536), width16),
        "int 65536 coerced to uint16",
    );
    Ok(())
}
