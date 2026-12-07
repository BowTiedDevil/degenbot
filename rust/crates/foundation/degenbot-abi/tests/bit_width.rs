//! The ABI type seam's bit-width refusal: a zero width is an error at every
//! spelling that carries it, never a repair to the width the caller did not ask
//! for.

use degenbot_abi::abi_types::type_::{AbiType, AbiTypeError, BitWidth};
use degenbot_abi::signature_parser::{parse_signature, ParseError};

#[test]
fn abi_uint_zero_bit_width_is_refused_not_repaired() {
    assert!(
        BitWidth::new(0).is_none(),
        "zero is not a bit width: a zero-width integer has no encoding"
    );

    for spelling in ["uint0", "int0", "(uint0)", "uint0[]", "int0[2]"] {
        assert!(
            matches!(
                AbiType::parse(spelling),
                Err(AbiTypeError::InvalidBitWidth { bits: 0, .. })
            ),
            "{spelling} must be refused for its zero bit width, not repaired to uint256: {:?}",
            AbiType::parse(spelling)
        );
    }

    assert!(
        matches!(
            AbiType::parse("uint8"),
            Ok(AbiType::Uint(bits)) if bits == BitWidth::BITS_8
        ),
        "the narrowest legal width still parses, so the refusal rejects the figure and not the type"
    );

    assert!(
        matches!(
            parse_signature("f(uint0)"),
            Err(ParseError::InvalidType {
                err: AbiTypeError::InvalidBitWidth { bits: 0, .. },
                ..
            })
        ),
        "a signature carries the same refusal: {:?}",
        parse_signature("f(uint0)")
    );
}
