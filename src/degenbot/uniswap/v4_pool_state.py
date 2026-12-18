"""State mixin for Uniswap V4 concentrated-liquidity pools.

Holds the pair's token companions and their read-only accessors. V4 pool
identity and fee fields live on :class:`UniswapV4Pool`; calculations live in
UniswapV4PoolCalc.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

from degenbot.uniswap.concentrated_liquidity_pool_state import ConcentratedLiquidityPoolState

if TYPE_CHECKING:
    from degenbot.erc20 import Erc20Token, NativeToken


class V4PoolState(ConcentratedLiquidityPoolState):
    """State for V4-style concentrated-liquidity pools.

    Immutable data set at construction:
    - _token0, _token1: the paired token companions (an ERC-20 or the
      conceptual native token on a V4 pair — ADR-097)
    """

    # Immutable — set once at construction
    _token0: Erc20Token | NativeToken
    _token1: Erc20Token | NativeToken

    @property
    def token0(self) -> Erc20Token | NativeToken:
        """Token0."""
        return self._token0

    @property
    def token1(self) -> Erc20Token | NativeToken:
        """Token1."""
        return self._token1

    @property
    def tokens(self) -> tuple[Erc20Token | NativeToken, Erc20Token | NativeToken]:
        """Tokens."""
        return self._token0, self._token1
