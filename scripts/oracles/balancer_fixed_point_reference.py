"""Balancer V2 FixedPoint arithmetic helpers."""

import balancer_log_exp_math_reference as log_exp_math
from evm_shim import (
    FOUR,
    MAX_POW_RELATIVE_ERROR,
    MAX_UINT256,
    ONE,
    TWO,
    EVMRevertError,
    PowVersion,
)

_ZERO = 0


def add(a: int, b: int) -> int:
    """Add two fixed-point numbers.

    Raises:
        EVMRevertError: ADD_OVERFLOW when a + b exceeds MAX_UINT256.

    """
    if a + b > MAX_UINT256:
        raise EVMRevertError(error="ADD_OVERFLOW")
    return a + b


def sub(a: int, b: int) -> int:
    """Subtract two fixed-point numbers.

    Raises:
        EVMRevertError: SUB_OVERFLOW when b > a.

    """
    if b > a:
        raise EVMRevertError(error="SUB_OVERFLOW")
    return a - b


def mul_down(a: int, b: int) -> int:
    """Multiply two fixed-point numbers, rounding down.

    Raises:
        EVMRevertError: MUL_OVERFLOW when a * b exceeds MAX_UINT256.

    """
    product = a * b
    if product > MAX_UINT256:
        raise EVMRevertError(error="MUL_OVERFLOW")
    return product // ONE


def mul_up(a: int, b: int) -> int:
    """Multiply two fixed-point numbers, rounding up.

    Raises:
        EVMRevertError: MUL_OVERFLOW when a * b exceeds MAX_UINT256.

    """
    product = a * b

    if product == 0:
        return _ZERO
    if product > MAX_UINT256:
        raise EVMRevertError(error="MUL_OVERFLOW")

    return (product - 1) // ONE + 1


def div_down(a: int, b: int) -> int:
    """Divide two fixed-point numbers, rounding down.

    Raises:
        EVMRevertError: ZERO_DIVISION when b == 0; DIV_INTERNAL when a * ONE
            exceeds MAX_UINT256.

    """
    if b == 0:
        raise EVMRevertError(error="ZERO_DIVISION")

    if a == 0:
        return _ZERO

    a_inflated = a * ONE
    if a_inflated > MAX_UINT256:
        raise EVMRevertError(error="DIV_INTERNAL")

    return a_inflated // b


def div_up(a: int, b: int) -> int:
    """Divide two fixed-point numbers, rounding up.

    Raises:
        EVMRevertError: ZERO_DIVISION when b == 0; DIV_INTERNAL when a * ONE
            exceeds MAX_UINT256.

    """
    if b == 0:
        raise EVMRevertError(error="ZERO_DIVISION")

    if a == 0:
        return _ZERO

    a_inflated = a * ONE
    if a_inflated > MAX_UINT256:
        raise EVMRevertError(error="DIV_INTERNAL")

    return ((a_inflated - 1) // b) + 1


def pow_down(x: int, y: int, *, version: PowVersion = PowVersion.V1) -> int:
    """Return x^y for fixed-point numbers, rounding down.

    The result is guaranteed not to be above the true value
    (that is, the error function expected - actual is always positive).

    The `version` parameter controls which deployed contract implementation to match:
    - V1: General path only (no fast paths). Used by WeightedPool2Tokens and other older contracts.
    - V2: Includes fast paths for y == ONE, TWO, FOUR. Used by newer WeightedPool contracts.

    Returns:
        The computed integer value.

    """
    if version == PowVersion.V2:
        if y == ONE:
            return x
        if y == TWO:
            return mul_down(x, x)
        if y == FOUR:
            square = mul_down(x, x)
            return mul_down(square, square)

    raw = log_exp_math.pow(x, y)
    max_error = add(mul_up(raw, MAX_POW_RELATIVE_ERROR), 1)
    if raw < max_error:
        return 0

    return sub(raw, max_error)


def pow_up(x: int, y: int, *, version: PowVersion = PowVersion.V1) -> int:
    """Return x^y for fixed-point numbers, rounding up.

    The result is guaranteed not to be below the true value
    (that is, the error function expected - actual is always negative).

    The `version` parameter controls which deployed contract implementation to match:
    - V1: General path only (no fast paths). Used by WeightedPool2Tokens and other older contracts.
    - V2: Includes fast paths for y == ONE, TWO, FOUR. Used by newer WeightedPool contracts.

    Returns:
        The computed integer value.

    """
    if version == PowVersion.V2:
        if y == ONE:
            return x
        if y == TWO:
            return mul_up(x, x)
        if y == FOUR:
            square = mul_up(x, x)
            return mul_up(square, square)

    raw = log_exp_math.pow(x, y)
    max_error = add(mul_up(raw, MAX_POW_RELATIVE_ERROR), 1)
    return add(raw, max_error)


def complement(x: int) -> int:
    """Return the fixed-point complement of x: ONE - x when x < ONE, else zero."""
    return ONE - x if x < ONE else _ZERO
