"""Aerodrome's resolved swap context: one record, both directions.

Both Aerodrome species answer a swap read by resolving the pool surface the read
runs against once — the canonical (token0, token1) reserves, their decimal
scales, the retained fee, and the input side the read names — then handing that
one shape to the species' wired Rust leaf. These tests pin the exact payload each
leaf hands the Rust seam (behaviour a seam refactor must not disturb) and the one
construction path both directions share.
"""

from __future__ import annotations

from fractions import Fraction
from typing import TYPE_CHECKING

import pytest

import degenbot.aerodrome.v2_pool_quoter as quoter_mod
from tests.helpers.aerodrome_pool_factory import make_aerodrome_v2_pool
from tests.helpers.erc20_factory import make_erc20
from tests.helpers.seam import Bot

if TYPE_CHECKING:
    from degenbot.aerodrome.pools import AerodromeV2Pool

STABLE_RESERVES = (1_000_000_000_000, 1_000_000_000_000_000_000)
VOLATILE_RESERVES = (1_000_000_000_000_000_000, 3_000_000_000_000)
FEE = (3, 1000)

LEAF_SEAMS = (
    "_rs_calc_exact_in_volatile",
    "_rs_calc_exact_in_stable_solidly",
    "_rs_calc_exact_out_volatile",
    "_rs_calc_exact_out_stable_solidly",
)

POOL_SPECIES = {
    True: {
        "fills": (("a1", "USDC"), ("b2", "DOLA")),
        "decimals": (6, 18),
        "reserves": STABLE_RESERVES,
        "pool_fill": "c3",
    },
    False: {
        "fills": (("d4", "WETH"), ("e5", "USDC")),
        "decimals": (18, 6),
        "reserves": VOLATILE_RESERVES,
        "pool_fill": "f6",
    },
}


def _pool(*, stable: bool) -> AerodromeV2Pool:
    species = POOL_SPECIES[stable]
    bot = Bot()
    tokens = [
        make_erc20(
            bot,
            address="0x" + fill * 20,
            name=symbol,
            symbol=symbol,
            decimals=species["decimals"][index],
        )
        for index, (fill, symbol) in enumerate(species["fills"])
    ]
    reserves_0, reserves_1 = species["reserves"]
    return make_aerodrome_v2_pool(
        address="0x" + species["pool_fill"] * 20,
        token0=tokens[0],
        token1=tokens[1],
        factory="0x" + "ff" * 20,
        fee=Fraction(*FEE),
        stable=stable,
        reserves_token0=reserves_0,
        reserves_token1=reserves_1,
        py_bot=bot,
    )


@pytest.fixture
def stable_pool() -> AerodromeV2Pool:
    return _pool(stable=True)


@pytest.fixture
def volatile_pool() -> AerodromeV2Pool:
    return _pool(stable=False)


@pytest.fixture
def seam_calls(monkeypatch: pytest.MonkeyPatch) -> list[tuple[str, tuple[object, ...]]]:
    """Record every call the leaves make into the Rust math seam."""
    calls: list[tuple[str, tuple[object, ...]]] = []

    def record(name: str):
        def seam(*args: object) -> int:
            calls.append((name, args))
            return 1

        return seam

    for name in LEAF_SEAMS:
        monkeypatch.setattr(quoter_mod, name, record(name))
    return calls


@pytest.fixture
def captured_context(monkeypatch: pytest.MonkeyPatch) -> list[object]:
    """Capture the context the wired leaf is handed, whichever direction it is."""
    seen: list[object] = []

    def capture(*, ctx: object, **_amount: int) -> int:
        seen.append(ctx)
        return 1

    for name in (
        "_leaf_tokens_out_volatile",
        "_leaf_tokens_out_stable",
        "_leaf_tokens_in_volatile",
        "_leaf_tokens_in_stable",
    ):
        monkeypatch.setattr(quoter_mod, name, capture)
    return seen


EXACT_IN_CASES = [
    pytest.param(
        "stable_pool",
        0,
        1_000_000,
        (
            "_rs_calc_exact_in_stable_solidly",
            (1_000_000, 0, *STABLE_RESERVES, 10**6, 10**18, *FEE),
        ),
        id="stable-exact-in-token0",
    ),
    pytest.param(
        "stable_pool",
        1,
        1_000_000,
        (
            "_rs_calc_exact_in_stable_solidly",
            (1_000_000, 1, *STABLE_RESERVES, 10**6, 10**18, *FEE),
        ),
        id="stable-exact-in-token1",
    ),
    pytest.param(
        "volatile_pool",
        0,
        10**15,
        ("_rs_calc_exact_in_volatile", (10**15, 0, *VOLATILE_RESERVES, *FEE)),
        id="volatile-exact-in-token0",
    ),
    pytest.param(
        "volatile_pool",
        1,
        10**15,
        ("_rs_calc_exact_in_volatile", (10**15, 1, *VOLATILE_RESERVES, *FEE)),
        id="volatile-exact-in-token1",
    ),
]

EXACT_OUT_CASES = [
    pytest.param(
        "stable_pool",
        1,
        5 * 10**11,
        (
            "_rs_calc_exact_out_stable_solidly",
            (5 * 10**11, 0, *STABLE_RESERVES, 10**6, 10**18, *FEE),
        ),
        id="stable-exact-out-token1",
    ),
    pytest.param(
        "stable_pool",
        0,
        5 * 10**11,
        (
            "_rs_calc_exact_out_stable_solidly",
            (5 * 10**11, 1, *STABLE_RESERVES, 10**6, 10**18, *FEE),
        ),
        id="stable-exact-out-token0",
    ),
    pytest.param(
        "volatile_pool",
        1,
        10**12,
        ("_rs_calc_exact_out_volatile", (*VOLATILE_RESERVES, 10**12, *FEE)),
        id="volatile-exact-out-token1",
    ),
    pytest.param(
        "volatile_pool",
        0,
        10**12,
        (
            "_rs_calc_exact_out_volatile",
            (VOLATILE_RESERVES[1], VOLATILE_RESERVES[0], 10**12, *FEE),
        ),
        id="volatile-exact-out-token0",
    ),
]


@pytest.mark.parametrize(("pool_fixture", "token_index", "amount_in", "expected"), EXACT_IN_CASES)
def test_exact_in_hands_the_leaf_the_resolved_surface(
    pool_fixture: str,
    token_index: int,
    amount_in: int,
    expected: tuple[str, tuple[object, ...]],
    request: pytest.FixtureRequest,
    seam_calls: list[tuple[str, tuple[object, ...]]],
) -> None:
    """The exact-in payload: the request amount, its direction, the pair's facts."""
    pool: AerodromeV2Pool = request.getfixturevalue(pool_fixture)
    token_in = pool._token0 if token_index == 0 else pool._token1

    pool.calculate_tokens_out_from_tokens_in(token_in, amount_in)

    assert seam_calls == [expected]


@pytest.mark.parametrize(("pool_fixture", "token_index", "amount_out", "expected"), EXACT_OUT_CASES)
def test_exact_out_hands_the_leaf_the_resolved_surface(
    pool_fixture: str,
    token_index: int,
    amount_out: int,
    expected: tuple[str, tuple[object, ...]],
    request: pytest.FixtureRequest,
    seam_calls: list[tuple[str, tuple[object, ...]]],
) -> None:
    """The exact-out payload: the request amount and the direction's reserve pair."""
    pool: AerodromeV2Pool = request.getfixturevalue(pool_fixture)
    token_out = pool._token0 if token_index == 0 else pool._token1

    pool.calculate_tokens_in_from_tokens_out(amount_out, token_out)

    assert seam_calls == [expected]


@pytest.mark.parametrize("pool_fixture", ["stable_pool", "volatile_pool"])
def test_both_directions_resolve_one_context(
    pool_fixture: str,
    request: pytest.FixtureRequest,
    captured_context: list[object],
) -> None:
    """One record feeds both directions: a symmetric pair resolves the same context."""
    pool: AerodromeV2Pool = request.getfixturevalue(pool_fixture)

    pool.calculate_tokens_out_from_tokens_in(pool._token0, 1_000)
    pool.calculate_tokens_in_from_tokens_out(1_000, pool._token1)

    assert len(captured_context) == 2
    context_in, context_out = captured_context
    assert isinstance(context_in, quoter_mod.ResolvedSwapContext)
    assert context_in == context_out


def test_the_context_derives_each_direction_view() -> None:
    """The direction views are the context's, so no caller builds a second shape."""
    context = quoter_mod.ResolvedSwapContext(
        token_in=1,
        reserves_0=11,
        reserves_1=22,
        decimals_0=10**6,
        decimals_1=10**18,
        fee=Fraction(3, 1000),
    )

    assert context.reserves_in == 22
    assert context.reserves_out == 11
