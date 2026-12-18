//! The one home of the empty-types-list rule.
//!
//! Every ABI entry point delegates its empty-slice admission here: encoding
//! zero values is the empty byte string, while decoding zero types names no
//! shape and is rejected before data is examined.

use degenbot_core::errors::AbiDecodeError;

/// The one owner of the empty-types-list rule.
///
/// Returns true when an encode call has zero types and should return the
/// empty byte string; returns Err(EmptyTypesList) when a decode call has zero
/// types; returns false when the caller should continue normally.
///
/// # Errors
///
/// Returns [`AbiDecodeError::EmptyTypesList`] for a zero-length decode list.
pub fn guard_empty_types(decode: bool, types_len: usize) -> Result<bool, AbiDecodeError> {
    if types_len != 0 {
        return Ok(false);
    }
    if decode {
        Err(AbiDecodeError::EmptyTypesList)
    } else {
        Ok(true)
    }
}
