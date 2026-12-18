"""Camelot invariant calculations.

Pure functions implementing the Camelot DEX's variant of the Solidly stable invariant.
Camelot uses its own f() and k() implementations that differ slightly from the
Solidly/Aerodrome versions.

The get_y solver is also Camelot-specific (different convergence check).
"""

from evm_shim import EVMRevertError
from solidly_stable_reference import calc_d as solidly_calc_d
from solidly_stable_reference import calc_k as solidly_calc_k


def f_camelot(x0: int, y: int) -> int:
    """Evaluate the Camelot invariant f(x0, y) = x0*y^3 + x0^3*y.

    Same mathematical form as Solidly/Aerodrome but with different operation ordering
    to match the Camelot contract's arithmetic.

    Returns:
        The computed integer value.

    """
    return (
        x0 * (y * y // 10**18 * y // 10**18) // 10**18
        + (x0 * x0 // 10**18 * x0 // 10**18) * y // 10**18
    )


def k_camelot(
    balance_0: int,
    balance_1: int,
    decimals_0: int,
    decimals_1: int,
) -> int:
    """Calculate the Camelot k invariant for unnormalized reserves.

    Camelot codebases import this name; the invariant is the shared Solidly
    `calc_k` implementation.

    Returns:
        The computed integer value.

    """
    return solidly_calc_k(balance_0, balance_1, decimals_0, decimals_1)


def get_y_camelot(
    x_0: int,
    xy: int,
    y: int,
    decimals0: int | None = None,  # ruff: ignore[unused-function-argument] — see below
    decimals1: int | None = None,  # ruff: ignore[unused-function-argument] — see below
) -> int:
    """Solve for y in the Camelot invariant using Newton's method.

    Uses the Solidly calc_d (same D function) but the Camelot f() and a
    simpler convergence check (delta <= 1 in either direction).

    ``decimals0`` / ``decimals1`` are accepted to align with the 5-arg
    ``get_y_func`` calling convention of ``calc_exact_in_stable`` (which
    Aerodrome's ``get_y_solidly`` needs for its edge-case ``calc_k``
    fallback). Camelot's Newton loop does NOT need them — it converges via
    ``solidly_calc_d`` alone — so they are ignored here. Passing them
    positionally (as ``calc_exact_in_stable`` does) is the supported form.

    Returns:
        The computed integer value.

    """
    for _ in range(255):
        y_prev = y
        k = f_camelot(x_0, y)
        if k < xy:
            dy = (xy - k) * 10**18 // solidly_calc_d(x_0, y)
            y += dy
        else:
            dy = (k - xy) * 10**18 // solidly_calc_d(x_0, y)
            y -= dy

        if y > y_prev:
            if y - y_prev <= 1:
                return y
        elif y_prev - y <= 1:
            return y
    raise EVMRevertError(error="Failed to converge on a value for y")
