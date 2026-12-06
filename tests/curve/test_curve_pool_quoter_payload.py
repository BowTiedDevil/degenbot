"""Curve's leaf payload: the balance-vector arm call a swap read makes.

Characterization of the ONE payload shape Curve hands its Rust arm: a coin
index pair, the input amount, the block the read resolved, and the hypothetical
balance vector when the read carries an override state. Curve's routing decides
*which* arm entry receives it (``get_dy`` for the pool's own coins,
``get_dy_underlying`` for a read that reaches through the base pool), and the
routing itself is family-owned: token membership of the pool, of its underlying
coins, and of its base pool is measured here and nowhere else.

These are the payload facts a shared leaf-context record would have to carry
verbatim, pinned before any convergence decision is allowed to move them.
"""

from __future__ import annotations

import dataclasses
from typing import TYPE_CHECKING, Any, cast

import pytest

from degenbot.checksum_cache import get_checksum_address
from degenbot.curve.pool_quoter import CurveSwapQuoter
from degenbot.curve.types import CurveStableswapPoolState
from degenbot.exceptions.pool import EVMRevertError, InvalidSwapInputAmount
from tests.helpers.erc20_factory import make_erc20
from tests.helpers.seam import Bot

if TYPE_CHECKING:
    from degenbot._ffi import CurveView
    from degenbot.erc20 import Erc20Token

BLOCK = 21_000_000
RESERVES = (1_000_000, 2_000_000, 3_000_000)


def _tokens(bot: Any, fills: tuple[str, ...]) -> tuple[Erc20Token, ...]:
    return tuple(
        make_erc20(
            bot,
            address="0x" + fill * 20,
            name=fill.upper(),
            symbol=fill.upper(),
            decimals=18,
        )
        for fill in fills
    )


@dataclasses.dataclass(frozen=True)
class _BasePool:
    tokens: tuple[Erc20Token, ...]
    balances: tuple[int, ...] = (1, 2)
    fee: int = 4_000_000


@dataclasses.dataclass(frozen=True)
class _Host:
    tokens: tuple[Erc20Token, ...]
    tokens_underlying: tuple[Erc20Token, ...] | None = None
    base_pool: _BasePool | None = None


class _RecordingArm:
    """The Rust arm's two entrypoints, recording the payload each one receives."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, tuple[Any, ...]]] = []

    def get_dy(
        self,
        i: int,
        j: int,
        dx: int,
        block_number: int,
        override_balances: Any | None = None,
    ) -> int:
        self.calls.append(("get_dy", (i, j, dx, block_number, override_balances)))
        return 7

    def get_dy_underlying(
        self,
        i: int,
        j: int,
        dx: int,
        block_number: int,
        override_balances: Any | None = None,
    ) -> int:
        self.calls.append(("get_dy_underlying", (i, j, dx, block_number, override_balances)))
        return 7


def _quoter(host: _Host, arm: _RecordingArm) -> CurveSwapQuoter:
    return CurveSwapQuoter(
        host,
        cast("CurveView", arm),
        resolve_block=lambda block_identifier: (
            BLOCK if block_identifier is None else int(cast("int", block_identifier))
        ),
    )


@pytest.fixture
def plain_host() -> _Host:
    bot = Bot()
    return _Host(tokens=_tokens(bot, ("a1", "b2")))


@pytest.fixture
def metapool_host() -> _Host:
    bot = Bot()
    meta, base_lp = _tokens(bot, ("a1", "b2"))
    coin_0, coin_1 = _tokens(bot, ("c3", "d4"))
    return _Host(
        tokens=(meta, base_lp),
        tokens_underlying=(meta, coin_0, coin_1),
        base_pool=_BasePool(tokens=(coin_0, coin_1)),
    )


def test_the_direct_read_payload_is_the_index_pair_and_the_resolved_block(
    plain_host: _Host,
) -> None:
    arm = _RecordingArm()
    quoter = _quoter(plain_host, arm)
    token_0, token_1 = plain_host.tokens

    answer = quoter.exact_in(token_0, token_1, 1_000)

    assert answer == 7
    assert arm.calls == [("get_dy", (0, 1, 1_000, BLOCK, None))]


def test_the_override_payload_is_the_balance_vector(plain_host: _Host) -> None:
    arm = _RecordingArm()
    quoter = _quoter(plain_host, arm)
    token_0, token_1 = plain_host.tokens
    override = CurveStableswapPoolState(
        address=get_checksum_address("0x" + "ff" * 20),
        balances=RESERVES,
        block=BLOCK,
    )

    quoter.exact_in(token_0, token_1, 1_000, override_state=override)

    assert arm.calls == [("get_dy", (0, 1, 1_000, BLOCK, list(RESERVES)))]


def test_a_read_spanning_the_base_pool_takes_the_underlying_payload(
    metapool_host: _Host,
) -> None:
    arm = _RecordingArm()
    quoter = _quoter(metapool_host, arm)
    meta, _base_lp = metapool_host.tokens
    _coin_0, coin_1 = cast("_BasePool", metapool_host.base_pool).tokens

    quoter.exact_in(meta, coin_1, 2_000)

    assert arm.calls == [("get_dy_underlying", (0, 2, 2_000, BLOCK, None))]


@pytest.mark.parametrize(("token_in_index", "token_out_index"), [(0, 1), (1, 0)])
def test_a_read_inside_the_base_pool_takes_the_underlying_payload(
    metapool_host: _Host, token_in_index: int, token_out_index: int
) -> None:
    arm = _RecordingArm()
    quoter = _quoter(metapool_host, arm)
    coin_0, coin_1 = cast("_BasePool", metapool_host.base_pool).tokens
    coins = (coin_0, coin_1)

    quoter.exact_in(coins[token_in_index], coins[token_out_index], 3_000)

    assert arm.calls == [
        ("get_dy_underlying", (token_in_index + 1, token_out_index + 1, 3_000, BLOCK, None))
    ]


def test_the_leaves_value_error_is_the_family_verdict(plain_host: _Host) -> None:
    class _RefusingArm(_RecordingArm):
        def get_dy(self, *args: Any, **kwargs: Any) -> int:
            msg = "D invariant failed"
            raise ValueError(msg)

    quoter = _quoter(plain_host, _RefusingArm())
    token_0, token_1 = plain_host.tokens

    with pytest.raises(EVMRevertError, match="D invariant failed"):
        quoter.exact_in(token_0, token_1, 1_000)


def test_a_non_positive_input_is_refused_before_the_arm(plain_host: _Host) -> None:
    arm = _RecordingArm()
    quoter = _quoter(plain_host, arm)
    token_0, token_1 = plain_host.tokens

    with pytest.raises(InvalidSwapInputAmount):
        quoter.exact_in(token_0, token_1, 0)

    assert arm.calls == []
