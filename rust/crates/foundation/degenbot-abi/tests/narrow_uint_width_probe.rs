//! INV-T4 probe: a narrow integer width is adopted, never validated, before
//! encoding — so an out-of-range magnitude reaches alloy's encoder.
//!
//! Both integer paths that can carry a narrow width take the target `BitWidth`
//! without comparing the magnitude against it: `AbiValue::from_str_arg`'s
//! uint/int arms (`abi_types/value.rs`) and `value_to_alloy_for_type`'s
//! `(Uint, Uint)` coercion arm (`abi_types/cached.rs`). `eth_abi` 6.0.0 refuses
//! the same values up front: `eth_abi.abi.encode(['uint8'], [300])` raises
//! `eth_abi.exceptions.ValueOutOfBounds: Cannot be encoded in 8 bits. Must be
//! bounded between [0, 255]`.
//!
//! Probe only — this lane does not fix the defect (the root fix is the
//! CF-adjacent ABI scope promoted from the INV distribution). The cases are
//! `#[ignore]`d so the boundary suite stays green while the defect stands, and
//! they are the invariant that fix must satisfy. Run them explicitly with
//! `just test-rust-nextest -p degenbot-abi --run-ignored ignored-only`.

use alloy::primitives::U256;
use degenbot_abi::abi_types::type_::{AbiType, BitWidth};
use degenbot_abi::abi_types::value::AbiValue;
use degenbot_abi::encoder::encode_for_types;
use degenbot_core::errors::AbiDecodeError;

/// The red side stays legible in the failure message: a refusal reports its
/// error, an encode reports the word it emitted.
fn observed(encoded: &Result<Vec<u8>, AbiDecodeError>) -> String {
    match encoded {
        Ok(bytes) => format!("0x{}", alloy::hex::encode(bytes)),
        Err(err) => format!("Err({err})"),
    }
}

#[test]
#[ignore = "INV-T4 probe: red until a narrow integer width is validated before encoding; run with --run-ignored ignored-only"]
fn uint8_value_300_is_refused_before_encoding() {
    let encoded = encode_for_types(
        &[AbiType::Uint(BitWidth::BITS_8)],
        &[AbiValue::Uint(U256::from(300_u64), BitWidth::BITS_8)],
    );

    assert!(
        matches!(encoded, Err(AbiDecodeError::UnsupportedType(_))),
        "uint8 was handed 300 and the encode path returned {}",
        observed(&encoded)
    );
}

#[test]
#[ignore = "INV-T4 probe: red until a narrow integer width is validated before parsing; run with --run-ignored ignored-only"]
fn from_str_arg_uint8_300_carries_the_width_unchecked() {
    let parsed = AbiValue::from_str_arg(&AbiType::Uint(BitWidth::BITS_8), "300");

    assert!(
        parsed.is_err(),
        "from_str_arg(uint8, \"300\") returned {parsed:?}"
    );
}
