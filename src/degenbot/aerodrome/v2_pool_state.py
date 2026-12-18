"""State mixin for Aerodrome V2 pools.

Holds the immutable construction data and its properties.
Different from V2PoolState: Aerodrome has a unidirectional fee and a stable flag
instead of directional fees.

No calculation logic — calculations live in AerodromeV2PoolCalc.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from fractions import Fraction

    from degenbot.erc20 import Erc20Token, NativeToken


class AerodromeV2PoolState:
    """State for Aerodrome V2 pools with unidirectional fee and stable/volatile mode.

    Matches the Aerodrome V2 contract's data model:
    - token0, token1: the paired ERC-20 tokens (immutable)
    - fee: unidirectional swap fee (immutable)
    - stable: whether the pool uses the Solidly stable invariant (immutable)
    """

    # Immutable — set once at construction
    _token0: Erc20Token | NativeToken
    _token1: Erc20Token | NativeToken
    _fee: Fraction
    _stable: bool

    @property
    def token0(self) -> Erc20Token | NativeToken:
        """The pool's token0."""
        return self._token0

    @property
    def token1(self) -> Erc20Token | NativeToken:
        """The pool's token1."""
        return self._token1

    @property
    def fee(self) -> Fraction:
        """The pool's unidirectional swap fee."""
        return self._fee

    @property
    def fee_token0(self) -> Fraction:
        """The fee for token0 → token1 swaps (same as fee_token1 for Aerodrome)."""
        return self._fee

    @property
    def fee_token1(self) -> Fraction:
        """The fee for token1 → token0 swaps (same as fee_token0 for Aerodrome)."""
        return self._fee

    @property
    def stable(self) -> bool:
        """Whether the pool uses the Solidly stable invariant."""
        return self._stable

    @property
    def tokens(self) -> tuple[Erc20Token | NativeToken, Erc20Token | NativeToken]:
        """The pool's ``(token0, token1)`` pair."""
        return self._token0, self._token1
