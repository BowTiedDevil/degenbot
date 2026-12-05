"""The V4 hook permission table has ONE owner: the Rust core.

A hook contract address's LOW 16 BITS are its permission bitmask (Uniswap
v4-core ``Hooks.sol``; ``ALL_HOOK_MASK`` is ``(1 << 14) - 1``, so only bits
0..=13 are permissions). The core owns the single interpretation of that mask —
which bit means which permission, and which permissions can change a swap's
amounts — and the Python companion reads those answers off the pool handle
(``Pool.active_hook_permissions`` / ``Pool.amount_modifying_hook_permissions``),
so the driver does no bit arithmetic and its ``Hooks`` enum carries no bit
values.

``_TABLE`` is the v4-core oracle both sides are checked against: the per-bit
cases walk all sixteen low bits (the fourteen permissions and the two that are
not), and the ownership cases pin the Python side as a reader of the core's
answer rather than a second copy of it. The amount-modifying column is not a
free parameter either — it decides the verdict a hypothetical read gets.
"""

from __future__ import annotations

import pytest

from degenbot.abi import encode as abi_encode
from degenbot.checksum_cache import get_checksum_address
from degenbot.crypto import keccak256
from degenbot.exceptions.pool import HookedPoolResult
from degenbot.uniswap.concentrated.types import LiquidityAtTick
from degenbot.uniswap.v4_liquidity_pool import Hooks, UniswapV4Pool, v4_currency
from degenbot.uniswap.v4_types import UniswapV4PoolState
from tests.helpers.erc20_factory import make_erc20
from tests.helpers.seam import Bot
from tests.helpers.v4_pool_factory import make_v4_pool

_FEE = 3000
_TICK_SPACING = 60
_V4_POOL_MANAGER = "0x000000000004444c5dc75cB358380D2e3dE08A90"
_SQRT_PRICE_1TO1 = 1 << 96
_LIQUIDITY = 10_000_000_000_000
_TICKS = {
    -60: LiquidityAtTick(liquidity_net=_LIQUIDITY, liquidity_gross=_LIQUIDITY, block=0),
    60: LiquidityAtTick(liquidity_net=-_LIQUIDITY, liquidity_gross=_LIQUIDITY, block=0),
}

#: The v4-core ``Hooks.sol`` permission table, ascending by bit:
#: ``(bit, permission name, can the hook change a swap's amounts)``. Bits 14 and
#: 15 are outside ``ALL_HOOK_MASK`` and are therefore not permissions at all.
_TABLE: tuple[tuple[int, str, bool], ...] = (
    (0, "AFTER_REMOVE_LIQUIDITY_RETURNS_DELTA", False),
    (1, "AFTER_ADD_LIQUIDITY_RETURNS_DELTA", False),
    (2, "AFTER_SWAP_RETURNS_DELTA", True),
    (3, "BEFORE_SWAP_RETURNS_DELTA", True),
    (4, "AFTER_DONATE", False),
    (5, "BEFORE_DONATE", False),
    (6, "AFTER_SWAP", True),
    (7, "BEFORE_SWAP", True),
    (8, "AFTER_REMOVE_LIQUIDITY", False),
    (9, "BEFORE_REMOVE_LIQUIDITY", False),
    (10, "AFTER_ADD_LIQUIDITY", False),
    (11, "BEFORE_ADD_LIQUIDITY", False),
    (12, "AFTER_INITIALIZE", False),
    (13, "BEFORE_INITIALIZE", False),
)

_ALL_BITS = tuple(range(16))


def _permission_name(bit: int) -> str | None:
    return next((name for position, name, _ in _TABLE if position == bit), None)


def _modifies_amounts(bit: int) -> bool:
    return next((modifies for position, _, modifies in _TABLE if position == bit), False)


def _hook_address(flags: int) -> str:
    """A hook address carrying ``flags`` in its low 16 bits."""
    return "0x" + "00" * 18 + f"{flags:04x}"


def _pool_id_for(token0, token1, hooks: str) -> str:
    return (
        "0x"
        + keccak256(
            abi_encode(
                types=["address", "address", "uint24", "int24", "address"],
                args=[
                    v4_currency(token0),
                    v4_currency(token1),
                    _FEE,
                    _TICK_SPACING,
                    get_checksum_address(hooks),
                ],
            ),
        ).hex()
    )


def _make_pool(flags: int) -> UniswapV4Pool:
    """A dense I/O-free V4 pool whose hook address carries ``flags``."""
    bot = Bot()
    token0 = make_erc20(bot, address="0x" + "41" * 20, name="T0", symbol="T0", decimals=18)
    token1 = make_erc20(bot, address="0x" + "42" * 20, name="T1", symbol="T1", decimals=18)
    hooks = _hook_address(flags)
    return make_v4_pool(
        pool_id=_pool_id_for(token0, token1, hooks),
        pool_manager_address=_V4_POOL_MANAGER,
        token0=token0,
        token1=token1,
        fee=_FEE,
        tick_spacing=_TICK_SPACING,
        hook_address=hooks,
        sqrt_price_x96=_SQRT_PRICE_1TO1,
        tick=0,
        liquidity=_LIQUIDITY,
        protocol_fee_zero_for_one=0,
        protocol_fee_one_for_zero=0,
        lp_fee=_FEE,
        tick_data=_TICKS,
        py_bot=bot,
    )


def _hypothetical_state(pool: UniswapV4Pool) -> UniswapV4PoolState:
    return UniswapV4PoolState(
        address=pool.address,
        block=0,
        liquidity=_LIQUIDITY,
        sqrt_price_x96=_SQRT_PRICE_1TO1,
        tick=0,
        tick_bitmap=set(),
        tick_data=dict(_TICKS),
        id=pool.pool_id,
    )


def _hypothetical_read(pool: UniswapV4Pool) -> int:
    return pool.calculate_tokens_out_from_tokens_in(
        pool.token0,
        1_000,
        override_state=_hypothetical_state(pool),
    )


@pytest.mark.parametrize("bit", _ALL_BITS)
def test_one_bit_is_exactly_the_permission_the_core_names(bit: int) -> None:
    """Every low bit's meaning is the table's, read back through the seam."""
    pool = _make_pool(1 << bit)
    name = _permission_name(bit)
    expected = set() if name is None else {name}

    assert {hook.name for hook in pool.active_hooks} == expected
    assert set(pool._py_pool.active_hook_permissions) == expected


def test_the_full_permission_table_crosses_the_seam_as_the_python_enum() -> None:
    """All fourteen permissions active: the enum IS the core's table."""
    pool = _make_pool(0x3FFF)

    assert pool.active_hooks == frozenset(Hooks)
    assert set(pool._py_pool.active_hook_permissions) == {name for _, name, _ in _TABLE}


def test_the_two_non_permission_bits_are_not_permissions() -> None:
    """``ALL_HOOK_MASK`` stops at bit 13: 14 and 15 name no permission."""
    pool = _make_pool(0xC000)

    assert pool.active_hooks == frozenset()
    assert pool._py_pool.active_hook_permissions == []


def test_the_python_enum_carries_no_bit_values() -> None:
    """The enum is a vocabulary of names; the mask has one owner, the core."""
    assert [member.value for member in Hooks] == [member.name for member in Hooks]
    assert not any(isinstance(member.value, int) for member in Hooks)


def test_the_amount_modifying_set_is_the_core_answer() -> None:
    """The classification the quoter verdicts on is the core's, not a Python set."""
    pool = _make_pool(0x3FFF)

    assert set(pool._py_pool.amount_modifying_hook_permissions) == {
        name for _, name, modifies in _TABLE if modifies
    }


@pytest.mark.parametrize("bit", _ALL_BITS)
def test_an_amount_modifying_bit_refuses_a_hypothetical_read(bit: int) -> None:
    """The classification's one observable consequence: a refused approximation.

    A live read is the pool's own state; a hypothetical (override-state) read is
    only an approximation when nothing runs between the read and the state, so
    an active amount-modifying hook is exactly the case the quoter refuses.
    """
    pool = _make_pool(1 << bit)

    if _modifies_amounts(bit):
        with pytest.raises(HookedPoolResult) as raised:
            _hypothetical_read(pool)
        assert {hook.name for hook in raised.value.hooks} == {_permission_name(bit)}
    else:
        assert _hypothetical_read(pool) > 0
