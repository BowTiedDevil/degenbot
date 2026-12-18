//! Helper functions: mulmod, compress, safe casts.
//!
//! These are small utility functions used across the concentrated liquidity math libraries.
//! They correspond to the Solidity Yul builtins and `OpenZeppelin` safe-cast
//! helpers.

use alloy::primitives::{I256, U256, U512};

use degenbot_core::errors::ConcentratedLiquidityMathError;

/// Compute the word position and bit position for a compressed tick.
///
/// Equivalent to Solidity `TickBitmap.position(tick)`:
/// `position(tick) = (tick >> 8, tick % 256)`.
///
/// Each bit in a 256-bit bitmap word corresponds to an initialized tick at
/// `word_pos * 256 + bit_pos` positions (scaled by tick spacing).
///
/// Note: Python's `%` operator always returns non-negative results for
/// positive divisors, matching Rust's `rem_euclid`.
#[must_use]
pub const fn tick_position(compressed: i32) -> (i16, u8) {
    // Precondition: `compressed` is a TickMath-bounded compressed tick
    // (|tick| <= 887272, spacing >= 1), so `word_pos = compressed >> 8` stays
    // within ±3465 and fits i16. An arbitrary i32 beyond ±8_388_607 would
    // truncate in the `as i16` cast. For negatives, >> 8 is an arithmetic
    // right shift; bit_pos is 0..255 and fits u8.
    let word_pos = compressed >> 8;
    let bit_pos = compressed.rem_euclid(256);
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    (word_pos as i16, bit_pos as u8)
}

/// Maximum value of uint160.
const MAX_UINT160: U256 = U256::from_limbs([
    0xffff_ffff_ffff_ffff_u64,
    0xffff_ffff_ffff_ffff_u64,
    0xffff_ffff_ffff_ffff_u64,
    0x0000_0000_0000_0000_u64,
]);

/// Compute `(x * y) % k`, matching Yul `mulmod` semantics.
///
/// Returns zero if `k` is zero (matching V4/Yul behavior). The V3 Solidity
/// contract reverts on division by zero instead — callers should check if
/// strict V3 behavior is needed.
#[must_use]
pub fn mulmod(x: U256, y: U256, k: U256) -> U256 {
    if k.is_zero() {
        return U256::ZERO;
    }
    let product = U512::from(x) * U512::from(y);
    let result = product % U512::from(k);
    // mulmod output fits in uint256 because (x*y) mod k < k ≤ U256::MAX
    result.to()
}

/// Compress a tick by its spacing, rounding toward negative infinity.
///
/// Matches Python's `//` operator and Solidity's division for positive
/// values. For negative values, uses [`i32::div_euclid`] which floors
/// toward negative infinity.
#[must_use]
pub const fn compress(tick: i32, tick_spacing: i32) -> i32 {
    tick.div_euclid(tick_spacing)
}

/// Safe cast to `uint160`. Returns an error if the value exceeds `uint160` max.
///
/// # Errors
///
/// Returns [`ConcentratedLiquidityMathError::SafeCastOverflow`] if `x` exceeds `uint160` max.
#[must_use = "safe-cast results should be checked"]
pub fn to_uint160(x: U256) -> Result<U256, ConcentratedLiquidityMathError> {
    if x > MAX_UINT160 {
        return Err(ConcentratedLiquidityMathError::SafeCastOverflow);
    }
    Ok(x)
}

/// Safe cast to `int128`. Returns an error if the value is out of range.
///
/// # Errors
///
/// Returns [`ConcentratedLiquidityMathError::SafeCastOverflow`] if `x` doesn't fit in `int128`.
#[must_use = "safe-cast results should be checked"]
pub fn to_int128(x: I256) -> Result<i128, ConcentratedLiquidityMathError> {
    // Check if the I256 value fits in i128 by extracting bytes and checking sign extension
    let bytes = x.to_be_bytes::<32>();
    // If any of the high 16 bytes differ from the sign bit, it's out of range
    let sign_byte = bytes[0];
    let high_all_same =
        bytes[0..16].iter().all(|&b| b == sign_byte) && (sign_byte == 0x00 || sign_byte == 0xFF);
    if !high_all_same {
        return Err(ConcentratedLiquidityMathError::SafeCastOverflow);
    }
    let low_bytes: [u8; 16] = bytes[16..32]
        .try_into()
        .map_err(|_| ConcentratedLiquidityMathError::SafeCastOverflow)?;
    Ok(i128::from_be_bytes(low_bytes))
}

/// Safe cast to `int256`. This is essentially a no-op validation function
/// used for overflow checks on arithmetic results in the Python code.
///
/// # Errors
///
/// Currently never errors — `I256` is already the target type.
#[must_use = "safe-cast results should be checked"]
pub const fn to_int256(x: I256) -> Result<I256, ConcentratedLiquidityMathError> {
    Ok(x)
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn test_mulmod_basic() {
        assert_eq!(
            mulmod(U256::from(5u64), U256::from(3u64), U256::from(7u64)),
            U256::from(1u64)
        );
    }

    #[test]
    fn test_mulmod_zero_k() {
        assert_eq!(
            mulmod(U256::from(5u64), U256::from(3u64), U256::ZERO),
            U256::ZERO
        );
    }

    #[test]
    fn test_compress() {
        assert_eq!(compress(100, 60), 1);
        assert_eq!(compress(-100, 60), -2);
        assert_eq!(compress(0, 60), 0);
    }

    #[test]
    fn test_to_uint160_valid() {
        assert_eq!(to_uint160(U256::from(100u64)).unwrap(), U256::from(100u64));
    }

    #[test]
    fn test_to_uint160_overflow() {
        assert!(to_uint160(U256::MAX).is_err());
    }

    #[test]
    fn to_int128_never_defaults_low_bytes_on_malformed_width() {
        // 16-byte slices are structurally fixed here; lock that a valid narrow
        // value preserves its exact low bytes and an out-of-range value refuses.
        let v = I256::try_from(-123_456_789_i64).unwrap();
        assert_eq!(to_int128(v).unwrap(), i128::from(-123_456_789_i64));
        assert!(to_int128(I256::MIN).is_err());
        assert!(to_int128(I256::MAX).is_err());
    }

    #[test]
    fn test_tick_position_positive() {
        assert_eq!(tick_position(0), (0, 0));
        assert_eq!(tick_position(1), (0, 1));
        assert_eq!(tick_position(255), (0, 255));
        assert_eq!(tick_position(256), (1, 0));
        assert_eq!(tick_position(257), (1, 1));
    }

    #[test]
    fn test_tick_position_negative() {
        // Python: -1 // 1 = -1, position(-1) = (-1 >> 8, -1 % 256) = (-1, 255)
        // Rust: -1_i32 >> 8 = -1 (arithmetic shift), -1_i32.rem_euclid(256) = 255
        assert_eq!(tick_position(-1), (-1, 255));
        // Python: -256 // 1 = -256, position(-256) = (-256 >> 8, -256 % 256) = (-1, 0)
        // Rust: -256_i32 >> 8 = -1, -256_i32.rem_euclid(256) = 0
        assert_eq!(tick_position(-256), (-1, 0));
        // Python: -257 // 1 = -257, position(-257) = (-257 >> 8, -257 % 256) = (-2, 255)
        // Rust: -257_i32 >> 8 = -2, -257_i32.rem_euclid(256) = 255
        assert_eq!(tick_position(-257), (-2, 255));
    }

    #[test]
    fn test_tick_position_matches_python() {
        // Python: position(tick) = (tick >> 8, tick % 256)
        for tick in [-1000_i32, -256, -1, 0, 1, 255, 256, 1000] {
            let (wp, bp) = tick_position(tick);
            let py_word_pos = tick >> 8;
            let py_bit_pos = tick.rem_euclid(256);
            assert_eq!(
                i32::from(wp),
                py_word_pos,
                "word_pos mismatch for tick {tick}"
            );
            assert_eq!(
                u32::from(bp),
                py_bit_pos.cast_unsigned(),
                "bit_pos mismatch for tick {tick}"
            );
        }
    }
}
