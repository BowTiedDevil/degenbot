"""Abstract base classes and protocols for pools, tokens, and state."""

import dataclasses

from .deployment import AbstractExchangeDeployment
from .erc20_token import AbstractErc20Token
from .liquidity_pool import AbstractLiquidityPool
from .pool_state import AbstractPoolState


@dataclasses.dataclass(slots=True, frozen=True)
class AbstractSimulationResult:
    """Pool-agnostic result of a swap simulation."""

    amount0_delta: int
    amount1_delta: int
    initial_state: AbstractPoolState
    final_state: AbstractPoolState


@dataclasses.dataclass(slots=True, frozen=True)
class UniswapSimulationResult(AbstractSimulationResult):
    """Common attributes for Uniswap V2 & V3 simulations."""


class AbstractRegistry:
    """Abstract base for pool and token registries."""


__all__ = (
    "AbstractErc20Token",
    "AbstractExchangeDeployment",
    "AbstractLiquidityPool",
    "AbstractPoolState",
    "AbstractRegistry",
    "AbstractSimulationResult",
    "UniswapSimulationResult",
)
