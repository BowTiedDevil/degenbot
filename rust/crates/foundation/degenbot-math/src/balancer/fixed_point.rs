//! Balancer V2 `FixedPoint` arithmetic helpers — direct port of the deployed
//! `FixedPoint` library
//! (`tier3-oracle/lib/balancer-src/solidity-utils/contracts/math/FixedPoint.sol`).
//!
//! 18-decimal fixed-point arithmetic with overflow checks vs `MAX_UINT256`,
//! matching the deployed Solidity checked-arithmetic reverts. The
//! `MAX_UINT256 = 2**256 - 1` cap is the EVM word-size bound, and
//! [`BalancerMathError`] carries the same `Errors.<TAG>` revert tags the
//! contracts raise.
//!
//! `pow_down`/`pow_up` take a [`PowVersion`] that selects V1 (general
//! path only) vs V2 (fast paths for `y == ONE`, `TWO`, `FOUR`). The
//! `pow_down`/`pow_up` math routes through [`crate::balancer::log_exp_math`] for
//! the general path; the V2 fast paths short-circuit to direct `mul_down`
//! / `mul_up` (no `MAX_POW_RELATIVE_ERROR` correction).

use alloy::primitives::{I256, U256};

use crate::balancer::constants::{PowVersion, FOUR, MAX_POW_RELATIVE_ERROR, ONE, TWO};
use crate::balancer::log_exp_math;
use crate::balancer::BalancerMathError;

/// `MAX_UINT256 = 2**256 - 1` — the EVM word-size bound.
pub const MAX_UINT256: U256 = U256::MAX;

/// `Result` alias for the FixedPoint port.
pub type Result<T> = std::result::Result<T, BalancerMathError>;

/// Unsigned floor division (`a / b`), kept as a named helper for the 1:1 port
/// correspondence with Solidity's `truncated_div` call sites.
///
/// `U256` is unsigned, so there is no sign to truncate; the only panic is
/// division by zero (`b == 0`), and every caller guards the divisor.
#[inline]
pub(crate) fn truncated_div(a: U256, b: U256) -> U256 {
    // U256 is unsigned, so this is just plain floor division (no sign
    // concerns). The LogExpMath port, which has signed intermediates,
    // uses its own signed `truncated_div`.
    a / b
}

/// Solidity `add(a, b)` — checked `MAX_UINT256` overflow.
pub fn add(a: U256, b: U256) -> Result<U256> {
    a.checked_add(b).ok_or(BalancerMathError::AddOverflow)
}

/// Solidity `sub(a, b)` — checked underflow (`b > a`).
pub fn sub(a: U256, b: U256) -> Result<U256> {
    a.checked_sub(b).ok_or(BalancerMathError::SubOverflow)
}

/// `mul_down(a, b) = a * b / ONE`, rounding down.
///
/// Matches the deployed `FixedPoint.mulDown` overflow guard: the product
/// `a * b` must fit `uint256`, else `Errors.MUL_OVERFLOW` reverts. The
/// checked multiply makes the refused class loud instead of truncating the
/// widened quotient to its low four limbs.
///
/// # Errors
///
/// Returns [`BalancerMathError::MulOverflow`] when `a * b > MAX_UINT256`.
pub fn mul_down(a: U256, b: U256) -> Result<U256> {
    let product = a.checked_mul(b).ok_or(BalancerMathError::MulOverflow)?;
    Ok(product / ONE)
}

/// `mul_up(a, b) = (a * b - 1) / ONE + 1`, rounding up.
///
/// Reverts on `a * b` overflow (except for the zero-product shortcut).
pub fn mul_up(a: U256, b: U256) -> Result<U256> {
    let product = a.checked_mul(b).ok_or(BalancerMathError::MulOverflow)?;
    if product.is_zero() {
        return Ok(U256::ZERO);
    }
    Ok((product - U256::from(1u64)) / ONE + U256::from(1u64))
}

/// `div_down(a, b) = a * ONE / b`, rounding down.
///
/// Reverts on `b == 0` (`ZERO_DIVISION`) and on `a * ONE` overflow
/// (`DIV_INTERNAL`).
pub fn div_down(a: U256, b: U256) -> Result<U256> {
    if b.is_zero() {
        return Err(BalancerMathError::ZeroDivision);
    }
    if a.is_zero() {
        return Ok(U256::ZERO);
    }
    let a_inflated = a.checked_mul(ONE).ok_or(BalancerMathError::DivInternal)?;
    Ok(truncated_div(a_inflated, b))
}

/// `div_up(a, b) = (a * ONE - 1) / b + 1`, rounding up.
///
/// Reverts on `b == 0` and `a * ONE` overflow.
pub fn div_up(a: U256, b: U256) -> Result<U256> {
    if b.is_zero() {
        return Err(BalancerMathError::ZeroDivision);
    }
    if a.is_zero() {
        return Ok(U256::ZERO);
    }
    let a_inflated = a.checked_mul(ONE).ok_or(BalancerMathError::DivInternal)?;
    Ok((a_inflated - U256::from(1u64)) / b + U256::from(1u64))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rounding {
    Down,
    Up,
}

impl Rounding {
    fn mul(self, a: U256, b: U256) -> Result<U256> {
        match self {
            Self::Down => mul_down(a, b),
            Self::Up => mul_up(a, b),
        }
    }
}

/// The shared pow ladder: V2 fast paths, then the general LogExpMath result
/// with the relative-error band applied in the requested rounding direction.
fn pow_rounded(x: U256, y: U256, version: PowVersion, rounding: Rounding) -> Result<U256> {
    if version == PowVersion::V2 {
        if y == ONE {
            return Ok(x);
        }
        if y == TWO {
            return rounding.mul(x, x);
        }
        if y == FOUR {
            let square = rounding.mul(x, x)?;
            return rounding.mul(square, square);
        }
    }

    let raw = log_exp_math::pow(x, I256::from_raw(y))?;
    let max_error = add(mul_up(raw, MAX_POW_RELATIVE_ERROR)?, U256::from(1u64))?;
    match rounding {
        Rounding::Down => {
            if raw < max_error {
                Ok(U256::ZERO)
            } else {
                sub(raw, max_error)
            }
        }
        Rounding::Up => add(raw, max_error),
    }
}

/// `pow_down(x, y) = x^y`, rounding down (the result is guaranteed not
/// to be above the true value).
///
/// `version` controls which deployed-contract path to mirror:
/// - `V1`: general path only (no fast paths). Used by `WeightedPool2Tokens`
///   and other older contracts.
/// - `V2`: fast paths for `y == ONE`, `TWO`, `FOUR` that bypass the
///   `MAX_POW_RELATIVE_ERROR` correction. Used by newer `WeightedPool`
///   contracts.
pub fn pow_down(x: U256, y: U256, version: PowVersion) -> Result<U256> {
    pow_rounded(x, y, version, Rounding::Down)
}

/// `pow_up(x, y) = x^y`, rounding up (the result is guaranteed not to be
/// below the true value).
///
/// See [`pow_down`] for the `version` fast-path semantics.
pub fn pow_up(x: U256, y: U256, version: PowVersion) -> Result<U256> {
    pow_rounded(x, y, version, Rounding::Up)
}

/// `complement(x) = ONE - x` if `x < ONE`, else 0.
#[must_use]
pub fn complement(x: U256) -> U256 {
    if x < ONE {
        ONE - x
    } else {
        U256::ZERO
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn add_overflow_returns_err() {
        let r = add(MAX_UINT256, U256::from(1u64));
        assert_eq!(r, Err(BalancerMathError::AddOverflow));
    }

    #[test]
    fn add_within_bounds() {
        assert_eq!(add(ONE, ONE), Ok(TWO));
    }

    #[test]
    fn sub_underflow_returns_err() {
        let r = sub(U256::ZERO, ONE);
        assert_eq!(r, Err(BalancerMathError::SubOverflow));
    }

    #[test]
    fn mul_down_reverts_on_product_overflow_like_mul_up() {
        let big = U256::from(1u128) << 128;
        assert_eq!(
            mul_down(big, big),
            Err(BalancerMathError::MulOverflow),
            "mul_down must refuse a product above uint256 instead of truncating the quotient"
        );
        assert_eq!(
            pow_down(U256::MAX, TWO, PowVersion::V2),
            Err(BalancerMathError::MulOverflow),
            "pow_down must surface the mul_down overflow"
        );
        assert_eq!(
            pow_up(U256::MAX, TWO, PowVersion::V2),
            Err(BalancerMathError::MulOverflow),
            "pow_up and pow_down must agree on the overflow class"
        );
    }

    #[test]
    fn div_by_zero_returns_err() {
        assert_eq!(
            div_down(ONE, U256::ZERO),
            Err(BalancerMathError::ZeroDivision)
        );
        assert_eq!(
            div_up(ONE, U256::ZERO),
            Err(BalancerMathError::ZeroDivision)
        );
    }

    #[test]
    fn complement_zero_above_one() {
        assert_eq!(complement(ONE), U256::ZERO);
        assert_eq!(complement(ONE + U256::from(1u64)), U256::ZERO);
        assert_eq!(complement(U256::ZERO), ONE);
    }

    #[test]
    fn pow_down_v2_fast_paths_match() {
        // y == ONE -> x (V2 only); V1 general path still applies the
        // MAX_POW_RELATIVE_ERROR correction.
        let x = ONE + U256::from(1u64);
        assert_eq!(pow_down(x, ONE, PowVersion::V2).unwrap(), x);
        // y == TWO -> mul_down(x, x) (V2).
        assert_eq!(
            pow_down(x, TWO, PowVersion::V2).unwrap(),
            mul_down(x, x).unwrap()
        );
        // y == FOUR -> mul_down(square, square) (V2).
        let sq = mul_down(x, x).unwrap();
        assert_eq!(
            pow_down(x, FOUR, PowVersion::V2).unwrap(),
            mul_down(sq, sq).unwrap()
        );
    }

    // Numerical-accuracy checks covering the branches the error-path/fast-path
    // corpus above does not: the V1 general path (via `log_exp_math::pow` +
    // `MAX_POW_RELATIVE_ERROR` correction), `pow_up`, fractional exponents, and
    // `complement` mid-range values. The V2 fast paths and error bounds are
    // already covered above and transitively by `stable_math`/`weighted_math`.

    #[test]
    fn pow_down_v1_rounds_below_exact_square() {
        // x^2 via V1 (general path) must be <= the exact x*x (rounds down).
        let x = U256::from(3u64) * ONE;
        let result = pow_down(x, TWO, PowVersion::V1).unwrap();
        let exact = mul_down(x, x).unwrap();
        assert!(result <= exact);
    }

    #[test]
    fn pow_down_v1_rounds_below_exact_fourth() {
        // x^4 via V1 must be <= the exact x^4 (rounds down).
        let x = U256::from(3u64) * ONE;
        let result = pow_down(x, FOUR, PowVersion::V1).unwrap();
        let square = mul_down(x, x).unwrap();
        let exact = mul_down(square, square).unwrap();
        assert!(result <= exact);
    }

    #[test]
    fn pow_up_v1_rounds_above_exact_square() {
        // x^2 via V1 must be >= the exact x*x (rounds up).
        let x = U256::from(3u64) * ONE;
        let result = pow_up(x, TWO, PowVersion::V1).unwrap();
        let exact = mul_up(x, x).unwrap();
        assert!(result >= exact);
    }

    #[test]
    fn pow_up_v1_rounds_above_exact_fourth() {
        // x^4 via V1 must be >= the exact x^4 (rounds up).
        let x = U256::from(3u64) * ONE;
        let result = pow_up(x, FOUR, PowVersion::V1).unwrap();
        let square = mul_up(x, x).unwrap();
        let exact = mul_up(square, square).unwrap();
        assert!(result >= exact);
    }

    #[test]
    fn pow_down_fractional_exponent_sqrt() {
        // 4^0.5 = 2, rounded down. Exercises the general path with a
        // fractional exponent (the V2 fast paths only handle ONE/TWO/FOUR).
        let half = U256::from(5u64) * U256::from(10u64).pow(U256::from(17u64));
        let result = pow_down(U256::from(4u64) * ONE, half, PowVersion::V2).unwrap();
        let two = U256::from(2u64) * ONE;
        // The general-path correction introduces a small relative error;
        // assert within 0.01% (the `MAX_POW_RELATIVE_ERROR` bound is 1e9).
        let delta = if result >= two {
            result - two
        } else {
            two - result
        };
        assert!(delta * U256::from(10_000u64) <= two);
    }

    #[test]
    fn complement_half() {
        // complement(0.5) = 0.5.
        let half = U256::from(5u64) * U256::from(10u64).pow(U256::from(17u64));
        assert_eq!(complement(half), half);
    }

    #[test]
    fn complement_small() {
        // complement(0.01) = 0.99.
        let one_pct = U256::from(10u64).pow(U256::from(16u64));
        let ninety_nine_pct = U256::from(99u64) * U256::from(10u64).pow(U256::from(16u64));
        assert_eq!(complement(one_pct), ninety_nine_pct);
    }
}
