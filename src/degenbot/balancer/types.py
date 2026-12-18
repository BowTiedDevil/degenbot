"""Balancer-specific data types and enums (pool state, rate provider)."""

import dataclasses

from degenbot.types.abstract import AbstractPoolState
from degenbot.types.aliases import BlockNumber


@dataclasses.dataclass(slots=True, frozen=True, kw_only=True)
class BalancerV2PoolState(AbstractPoolState):
    """BalancerV2PoolState class."""

    balances: tuple[int, ...]


@dataclasses.dataclass(slots=True, frozen=True, kw_only=True)
class BalancerV2WeightedPoolExternalUpdate:
    """State update for a Balancer V2 weighted pool."""

    block_number: BlockNumber
    balances: tuple[int, ...]


@dataclasses.dataclass(slots=True, frozen=True, kw_only=True)
class BalancerV2StablePoolExternalUpdate:
    """State update for a Balancer V2 stable pool.

    Carries the pool's balances, block, and an optional amplification coefficient.
    The Rust core stores ``amp`` immutably, so ``external_update`` refuses an
    update whose ``amp`` differs from the registered value instead of silently
    applying the balances with the new A dropped.
    """

    block_number: BlockNumber
    balances: tuple[int, ...]
    amp: int | None = None
