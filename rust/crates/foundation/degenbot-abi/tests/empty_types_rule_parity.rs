//! Empty-types-list rule parity across the ABI entry points.

#![expect(clippy::expect_used, reason = "test assertions fail loudly")]

use degenbot_abi::abi_types::cached::CachedAbiTypes;
use degenbot_abi::abi_types::type_::AbiType;
use degenbot_abi::abi_types::value::AbiValue;
use degenbot_abi::decoder::{decode_for_types, decode_rust};
use degenbot_abi::encoder::{encode_for_types, encode_packed_rust, encode_rust};
use degenbot_core::errors::AbiDecodeError;

#[test]
fn empty_types_rule_decode_entry_points_reject_identically() {
    let no_types: &[AbiType] = &[];
    assert!(matches!(
        decode_rust(&[], b"some data"),
        Err(AbiDecodeError::EmptyTypesList)
    ));
    assert!(matches!(
        decode_for_types(no_types, b"some data"),
        Err(AbiDecodeError::EmptyTypesList)
    ));
    assert!(matches!(
        decode_for_types(no_types, &[]),
        Err(AbiDecodeError::EmptyTypesList)
    ));
    assert!(matches!(
        CachedAbiTypes::new(&[]),
        Err(AbiDecodeError::EmptyTypesList)
    ));
    assert!(matches!(
        CachedAbiTypes::from_abi_types(no_types),
        Err(AbiDecodeError::EmptyTypesList)
    ));
}

#[test]
fn empty_types_rule_encode_entry_points_return_empty_bytes() {
    let no_types: &[AbiType] = &[];
    let no_values: &[AbiValue] = &[];
    let empty: Vec<u8> = Vec::new();
    assert_eq!(encode_rust(&[], no_values).expect("empty encode"), empty);
    assert_eq!(
        encode_for_types(no_types, no_values).expect("empty encode"),
        empty
    );
    assert_eq!(
        encode_packed_rust(&[], no_values).expect("empty packed encode"),
        empty
    );
}
