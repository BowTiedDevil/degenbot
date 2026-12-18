"""Arbitrage-specific exceptions (solver, encoding, incompatible invariant)."""

from fractions import Fraction
from typing import Any

# The Rust-raised admission/registration errors are re-exported via the
# package home (``degenbot.exceptions``), which bridges them from ``_ffi``.
# Sourcing them from the package keeps ``from degenbot.exceptions.arbitrage
# import HookedPoolRejectedError`` working without this leaf reaching into
# ``_ffi`` (ADR-013: the Pydantic barrier — ``_ffi`` only in ``__init__.py``).
from degenbot.exceptions import (  # ruff:ignore[unused-import]
    DynamicFeePoolRejectedError,
    HighFeePoolRejectedError,
    HookedPoolRejectedError,
    PoolAlreadyRegisteredError,
    PoolRegistrationError,
    SpecViolationError,
    TickMapIntakeInconsistentError,
)
from degenbot.exceptions.base import DegenbotError

"""
Exceptions defined here are raised by classes and functions in the `arbitrage` module.

The ``HookedPoolRejectedError`` / ``DynamicFeePoolRejectedError`` names are
direct alias re-exports of the Rust ``#[pyclass]`` admission-error types (the
companion imports its own FFI seam). They are *not* re-exported under
:class:`ArbitrageError` — the documented contract is that these V4 pool
*admission* refusals root at ``ValueError`` (via
:class:`degenbot._ffi.PoolRegistrationError`) and stay distinct from the
:class:`ArbitrageError`-rooted *policy* rejections like
:class:`PathRejectedError`. See ``PathRejectedError``'s docstring for the
admission-vs-policy contrast. Aliasing (not subclassing) preserves type
identity so Python-side ``except HookedPoolRejectedError:`` matches the
instances Rust raises.
"""


class ArbitrageError(DegenbotError):
    """Exception raised inside arbitrage helpers."""


class ArbCalculationError(ArbitrageError):
    """Raised when an arbitrage calculation fails."""


class RateOfExchangeBelowMinimum(ArbitrageError):
    """The rate of exchange for the path is below the minimum."""

    def __init__(self, rate: Fraction) -> None:
        """Initialize the instance."""
        self.rate = rate
        super().__init__(message=f"Rate of exchange {rate} below minimum.")


class InvalidSwapPathError(ArbitrageError):
    """Raised in arbitrage helper constructors when the provided path is invalid."""


class DirectionResolutionError(ArbitrageError):
    """A discovered path's hop directions could not be resolved to a closed token cycle.

    The pathfinder contract guarantees every yielded path starts and ends at
    one of the requested boundary tokens ({WETH, native}), so a failure here
    is an invariant violation between the DB subgraph edges and the
    constructed pool objects (e.g. a pool built with different token0/token1
    than the subgraph edge used) — a bug, not a skippable condition.
    """


class PathRejectedError(ArbitrageError):
    """A path candidate was rejected by a path-composition policy predicate.

    Policy rejection is distinct from the Rust core's pool *admission* floor
    (``HookedPoolRejectedError`` / ``DynamicFeePoolRejectedError``, which
    subclass ``ValueError``). Policy rejects by deployment rule (token
    denylist/allowlist, hop-count, min-liquidity, duplicate-pool); admission
    rejects by correctness floor. Callers classify by type so the two
    hierarchies (``ArbitrageError`` vs ``ValueError``) stay separable.
    """


class TokenDenylistedError(PathRejectedError):
    """An intermediate or profit token is not permitted by the policy.

    Covers both denylist membership and allowlist absence. ``token`` is the
    checksummed offending token address.
    """

    def __init__(self, *, token: str) -> None:
        """Initialize the instance."""
        self.token = token
        msg = f"Token {token} is not permitted by the path policy."
        super().__init__(message=msg)


class HopCountExceededError(PathRejectedError):
    """The path exceeds the configured maximum hop count."""

    def __init__(self, *, hop_count: int, max_hops: int) -> None:
        """Initialize the instance."""
        self.hop_count = hop_count
        self.max_hops = max_hops
        msg = f"Path has {hop_count} hops, exceeding the maximum of {max_hops}."
        super().__init__(message=msg)


class HopCountInsufficientError(PathRejectedError):
    """The path is below the configured minimum hop count."""

    def __init__(self, *, hop_count: int, min_hops: int) -> None:
        """Initialize the instance."""
        self.hop_count = hop_count
        self.min_hops = min_hops
        msg = f"Path has {hop_count} hops, below the minimum of {min_hops}."
        super().__init__(message=msg)


class InsufficientLiquidityError(PathRejectedError):
    """A pool's liquidity proxy is below the configured minimum.

    ``liquidity`` is the value returned by the caller-supplied ``liquidity_of``
    extractor (the library does not encode pool-type-specific liquidity math).
    """

    def __init__(self, *, liquidity: int, min_liquidity: int) -> None:
        """Initialize the instance."""
        self.liquidity = liquidity
        self.min_liquidity = min_liquidity
        msg = f"Pool liquidity {liquidity} below the minimum of {min_liquidity}."
        super().__init__(message=msg)


class LiquidityUnmeasuredError(PathRejectedError):
    """The configured liquidity floor required a reading the hop did not carry.

    ``pool_id`` names the hop whose liquidity proxy/extractor answered
    nothing. A configured gate is never silently disabled by a missing
    measurement.
    """

    def __init__(self, *, pool_id: int) -> None:
        """Initialize the instance."""
        self.pool_id = pool_id
        msg = f"Pool {pool_id} has no liquidity reading for the configured floor."
        super().__init__(message=msg)


class DuplicatePoolError(PathRejectedError):
    """The same pool appears more than once in the path.

    A degenerate, non-executable cycle. V2/V3 pools are keyed by address; V4
    pools by ``pool_id`` hex. ``pool`` is the duplicated pool's identity key.
    """

    def __init__(self, *, pool: str) -> None:
        """Initialize the instance."""
        self.pool = pool
        msg = f"Pool {pool} appears more than once in the path."
        super().__init__(message=msg)


class NoLiquidity(ArbitrageError):
    """Raised if a pool has no liquidity for the requested operation."""


class InvalidForwardAmount(ArbitrageError):
    """Raised when a forward amount is invalid for the requested path."""


class IncompatiblePoolInvariant(ArbitrageError):
    """Raised when a pool's invariant type is not supported for arbitrage path construction.

    For example, Aerodrome stable pools.
    """


class Unprofitable(ArbitrageError):
    """Raised when no profitable arbitrage opportunity is found."""


class NoSolverSolution(ArbitrageError):
    """Raised when the solver cannot converge on a solution."""

    def __init__(self, message: str = "Solver failed to converge on a solution.") -> None:
        """Initialize the instance."""
        self.message = message
        super().__init__(message=message)

    def __reduce__(self) -> tuple[Any, ...]:
        """Return pickling information.

        Returns:
            The computed value.

        """
        # Pickling will raise an exception if a reduction method is not defined
        return self.__class__, (self.message,)


class OptimizationError(ArbitrageError):
    """Raised when a solver fails to find a profitable solution.

    The solver either fails to converge or receives invalid inputs.

    Attributes
    ----------
    message : str
        Human-readable error message explaining why optimization failed.
    iterations : int
        Number of iterations completed before failure (if applicable).
    method : str | None
        The solver method that was attempted (if applicable).

    """

    def __init__(
        self,
        message: str,
        *,
        iterations: int = 0,
        method: str | None = None,
    ) -> None:
        """Initialize the instance."""
        self.message = message
        self.iterations = iterations
        self.method = method
        super().__init__(message=message)

    def __reduce__(self) -> tuple[Any, ...]:
        """Return pickling information.

        Returns:
            The computed value.

        """
        return (
            self.__class__,
            (self.message,),
            {"iterations": self.iterations, "method": self.method},
        )
