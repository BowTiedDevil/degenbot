"""Integration tests for EngineRegistry.register_path pool-driven API.

register_path takes a sequence of (pool, zero_for_one) pairs, resolves each
pool's engine key from the registry's key maps, + dispatches (key, zfo) pairs
to the engine's register_and_solve_path. The Python PathInfo relay is
retired — register_path no longer builds/stores a Python PathInfo; the candidate
resolves the encoder's composers::PathInfo from the returned path_id via
PyArbitrageEngine.path_info_for_core. These tests assert the key-dispatch
contract (the Python-side responsibility that remains). They use a Fake engine
(AGENTS.md prefers Fakes over mocks) + seed the key maps directly, so no live
Rust engine / BotState is needed.
"""

from __future__ import annotations

from dataclasses import dataclass
from fractions import Fraction
from typing import Any

import pytest

from degenbot.arbitrage.engine_registry import ArbitrageEngine, EngineRegistry
from degenbot.constants import ZERO_ADDRESS
from degenbot.exceptions import (
    DegenbotTypeError,
    UnsupportedCapabilityKind,
    UnsupportedPathCapabilityError,
)
from degenbot.utils.bytes import to_0x_hex
from tests.fakes.bot import FakeBot as _FakeBot
from tests.helpers.aerodrome_pool_factory import make_aerodrome_v2_pool
from tests.helpers.erc20_factory import make_erc20
from tests.helpers.seam import Bot
from tests.helpers.v2_pool_factory import make_v2_pool
from tests.helpers.v3_pool_factory import make_v3_pool
from tests.types.test_concrete_pool_construction import (
    _make_uniswap_v2_pool,
    _make_uniswap_v3_pool,
    _make_uniswap_v4_pool,
    _make_usdc,
    _make_weth,
)


class FakeArbitrageEngine:
    """Records register_and_solve_path calls; returns monotonic path ids.

    Its identity lookups answer from a declared identity table, standing in for
    the SHARED BotState's registration tables (the core's identity owner). The
    registry itself holds no map: a test declares the identities it needs here,
    and the registry resolves each hop by asking.
    """

    def __init__(self) -> None:
        self.calls: list[list[tuple[int, bool]]] = []
        self.identity_asks: list[tuple[str, str]] = []
        self._identities: dict[tuple[str, str], int] = {}
        self._next_id = 1

    def register_identity(self, family_tag: str, address: str, pool_id: int) -> None:
        self._identities[family_tag, address.lower()] = pool_id

    def pool_id_for_pool(self, family_tag: str, address: str) -> int | None:
        self.identity_asks.append((family_tag, address.lower()))
        return self._identities.get((family_tag, address.lower()))

    def pool_id_for_v4_pool(self, pool_manager: str, pool_id_hex: str) -> int | None:
        self.identity_asks.append(("v4", f"{pool_manager}/{pool_id_hex}".lower()))
        return self._identities.get(("v4", f"{pool_manager}/{pool_id_hex}".lower()))

    def register_and_solve_path(self, hops: list[tuple[int, bool]]) -> int:
        self.calls.append(list(hops))
        path_id = self._next_id
        self._next_id += 1
        return path_id


def test_register_path_dispatches_keys_and_directions(py_bot) -> None:
    """register_path maps each pool to its engine key + direction. No
    Python PathInfo is built/stored — the returned path_id is the handle the
    candidate resolves composers::PathInfo from."""
    fake = FakeArbitrageEngine()
    registry = EngineRegistry(bot=None, engine=fake)

    v2 = _make_uniswap_v2_pool(py_bot)
    v3 = _make_uniswap_v3_pool(py_bot)
    fake.register_identity("v2", v2.address, 100)
    fake.register_identity("v3", v3.address, 200)

    pools_and_zfos = [(v2, True), (v3, False)]

    path_id = registry.register_path(pools_and_zfos)

    assert fake.calls == [[(100, True), (200, False)]]
    assert isinstance(path_id, int)


def test_register_path_v4_keyed_by_the_manager_and_pool_id_pair(py_bot) -> None:
    """A V4 pool resolves its engine key by the (PoolManager, pool_id) pair.

    One manager hosts many pools, so the pair — not the pool id alone — is the
    identity the core answers with.
    """
    fake = FakeArbitrageEngine()
    registry = EngineRegistry(bot=None, engine=fake)

    v4 = _make_uniswap_v4_pool(py_bot)
    pool_id_hex = to_0x_hex(v4.pool_id)
    fake.register_identity("v4", f"{v4.address}/{pool_id_hex}", 999)

    path_id = registry.register_path([(v4, True)])

    assert fake.calls == [[(999, True)]]
    assert fake.identity_asks == [("v4", f"{v4.address}/{pool_id_hex}".lower())]
    assert isinstance(path_id, int)


def test_register_path_refuses_an_unregistered_identity(py_bot) -> None:
    """An unregistered identity is a typed ValueError, not a stale cached key."""
    fake = FakeArbitrageEngine()
    registry = EngineRegistry(bot=None, engine=fake)
    v2 = _make_uniswap_v2_pool(py_bot)

    with pytest.raises(ValueError, match="Pool not registered"):
        registry.register_path([(v2, True)])


def test_pool_id_refuses_an_unsupported_pool_family() -> None:
    """A non-pool object is refused by name, never queried as V3."""
    fake = FakeArbitrageEngine()
    registry = EngineRegistry(bot=None, engine=fake)

    with pytest.raises(DegenbotTypeError, match="Unsupported pool family"):
        registry.pool_id(object())  # type: ignore[arg-type]
    assert fake.identity_asks == []


# live-invariant gate (ADR-087 D2): watches the live `EngineRegistry` namespace against a
# Python-side per-family identity map or claim table; not tripwire precedent.
def test_pool_identity_is_derived_from_the_real_shared_bot_state() -> None:
    """Against the REAL pyclass: the id comes from the shared BotState.

    No Python map is seeded. The pool is registered in the core through
    ``py_bot.register_v2_pool`` and every identity read resolves it from there —
    the core is the only identity owner left.
    """
    bot = _FakeBot(py_bot=Bot())
    registry = EngineRegistry(bot=bot)
    address = "0x00000000000000000000000000000000000000aa"
    key, _ = bot._py_bot.register_v2_pool(
        address=address,
        token0="0x00000000000000000000000000000000000000b0",
        token1="0x00000000000000000000000000000000000000b1",
        reserve0=1_000_000,
        reserve1=1_000_000,
        gamma_numer0=997,
        fee_denom0=1000,
        gamma_numer1=997,
        fee_denom1=1000,
        factory="0x00000000000000000000000000000000000000b2",
    )

    assert registry.engine.pool_id_for_pool("v2", address) == key
    assert registry.knows_pool(address) is True
    # A family that is not registered at this address has no id of its own.
    assert registry.engine.pool_id_for_pool("v3", address) is None
    # And the registry holds no per-family identity map or claim table.
    assert not any(name.endswith(("_keys", "_inflight", "_claims")) for name in vars(registry))


@dataclass(frozen=True)
class FourHopV2V3Route:
    """The V2/V3 four-hop mix that sits outside the encoder's shape key."""

    engine: ArbitrageEngine
    hops: list[tuple[int, bool]]
    v2_pools: tuple[Any, ...]
    v3_pools: tuple[Any, ...]


@pytest.fixture
def four_hop_v2_v3_route() -> FourHopV2V3Route:
    """Build the refused route: two V2 hops then two V3 hops, one engine.

    The pools are read back for their shared-core ids only, so the construction
    needs no live RPC: every pool is an I/O-free companion over the test's own
    engine.
    """
    py_bot = Bot()
    weth = make_erc20(
        py_bot,
        "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2",
        name="Wrapped Ether",
        symbol="WETH",
        decimals=18,
    )
    token_a = make_erc20(
        py_bot,
        "0xAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        name="Token A",
        symbol="A",
        decimals=18,
    )
    v2_a = make_v2_pool(
        "0x2100000000000000000000000000000000000000",
        token0=weth,
        token1=token_a,
        factory=ZERO_ADDRESS,
        fee_token0=Fraction(3, 1000),
        fee_token1=Fraction(3, 1000),
        reserves_token0=800 * 10**18,
        reserves_token1=1_600_000 * 10**18,
        py_bot=py_bot,
    )
    v2_b = make_v2_pool(
        "0x2200000000000000000000000000000000000000",
        token0=token_a,
        token1=weth,
        factory=ZERO_ADDRESS,
        fee_token0=Fraction(3, 1000),
        fee_token1=Fraction(3, 1000),
        reserves_token0=1_500_000 * 10**18,
        reserves_token1=800 * 10**18,
        py_bot=py_bot,
    )
    v3_a = make_v3_pool(
        "0x2300000000000000000000000000000000000000",
        token0=weth,
        token1=token_a,
        factory="0x1F98431c8aD98523631AE4a59f267346ea31F984",
        fee=500,
        tick_spacing=10,
        sqrt_price_x96=1 << 96,
        tick=0,
        liquidity=1_000_000,
        py_bot=py_bot,
    )
    v3_b = make_v3_pool(
        "0x2400000000000000000000000000000000000000",
        token0=token_a,
        token1=weth,
        factory="0x1F98431c8aD98523631AE4a59f267346ea31F984",
        fee=500,
        tick_spacing=10,
        sqrt_price_x96=1 << 96,
        tick=0,
        liquidity=1_000_000,
        py_bot=py_bot,
    )
    engine = ArbitrageEngine(py_bot=py_bot)
    hops = [
        (v2_a._py_pool.engine_pool_id, True),
        (v2_b._py_pool.engine_pool_id, True),
        (v3_a._py_pool.engine_pool_id, False),
        (v3_b._py_pool.engine_pool_id, False),
    ]
    return FourHopV2V3Route(engine=engine, hops=hops, v2_pools=(v2_a, v2_b), v3_pools=(v3_a, v3_b))


def test_the_four_hop_route_fixture_provides_the_v2_v3_mix(
    four_hop_v2_v3_route: FourHopV2V3Route,
) -> None:
    """The fixture's provision, pinned: the mix the shape key cannot encode.

    Two V2 hops then two V3 hops, each naming ITS own engine pool, and no path
    registered by the construction — the inputs the refusal below reads.
    """
    route = four_hop_v2_v3_route
    pool_ids = [pool_id for pool_id, _ in route.hops]

    assert [zero_for_one for _, zero_for_one in route.hops] == [True, True, False, False]
    assert len(set(pool_ids)) == 4, "four distinct pools, two per family"
    assert [
        pool._py_pool.engine_pool_id for pool in (*route.v2_pools, *route.v3_pools)
    ] == pool_ids, "the hops are exactly the four pools the fixture built"
    assert route.engine.path_count() == 0, "the construction registers no path"


def test_register_path_refuses_a_route_without_a_command_producer(
    four_hop_v2_v3_route: FourHopV2V3Route,
) -> None:
    """A supported-family route the encoder has no producer for raises the typed
    capability refusal (ADR-107 D7): a four-hop V2/V3 mix is outside the shape
    key, so admission refuses it before the registry, and the classification
    crosses as data (`kind` / `family` / `hop`), never as message text.
    """
    route = four_hop_v2_v3_route

    with pytest.raises(UnsupportedPathCapabilityError) as refusal_info:
        route.engine.register_path(route.hops)

    refusal = refusal_info.value
    assert isinstance(refusal, ValueError), "the legacy catch keeps working"
    assert refusal.kind == UnsupportedCapabilityKind.RouteShape
    assert refusal.family is None, "a route-level refusal names no single family"
    assert refusal.hop is None
    assert "4-hop" in str(refusal)
    assert route.engine.path_count() == 0, "a refused route creates no registry entry"


def test_bot_none_without_engine_raises() -> None:
    """Production path requires a bot when no engine is supplied."""
    with pytest.raises(ValueError, match=r"engine.*bot|bot.*engine"):
        EngineRegistry(bot=None)


def test_bot_supplies_py_bot_to_real_engine() -> None:
    """EngineRegistry(bot=bot) constructs the real engine against bot._py_bot.

    ADR-006 D1: the engine shares the bot's BotState. The live registration path
    is ``Bot.register_v*`` (ADR-006 D3 deleted the unreachable pyo3 engine
    ``register_*`` surface); registering a V2 pool against the bot's py_bot must
    be visible to the engine's ``reserve_pair_pool_count``.
    """
    bot = _FakeBot(py_bot=Bot())
    registry = EngineRegistry(bot=bot)

    assert isinstance(registry.engine, ArbitrageEngine)
    bot._py_bot.register_v2_pool(
        address="0x0000000000000000000000000000000000000001",
        token0="0x0000000000000000000000000000000000000002",
        token1="0x0000000000000000000000000000000000000003",
        reserve0=1_000_000,
        reserve1=1_000_000,
        gamma_numer0=997,
        fee_denom0=1000,
        gamma_numer1=997,
        fee_denom1=1000,
        factory="0x0000000000000000000000000000000000000004",
    )
    assert registry.engine.reserve_pair_pool_count() == 1


def test_register_path_dispatches_aerodrome_key(py_bot) -> None:
    """An Aerodrome pool routes its shared-core key through register_path.

    register_aerodrome_pool caches the pool_id (the engine's derive_hop_type
    classifies it as HopType::SolidlyStable at register_path time, so no engine-
    side tag passes through the (key, zfo) tuple). The Solidly HopInfo
    build moved to the Rust projection (path_info_for_core returns
    UnsupportedHopType for Solidly — matching the pre-flatten encode gap), so
    the Python relay no longer classifies the hop family. Key-dispatch only.
    """
    fake = FakeArbitrageEngine()
    registry = EngineRegistry(bot=None, engine=fake)

    usdc = _make_usdc(py_bot)
    weth = _make_weth(py_bot)
    aero = make_aerodrome_v2_pool(
        token0=usdc,
        token1=weth,
        fee=Fraction(3, 1000),
        stable=True,
        reserves_token0=1_000_000 * 10**6,
        reserves_token1=1000 * 10**18,
    )
    # The pool's shared-core id, read off its core handle.
    aero_key = registry.register_aerodrome_pool(aero)
    assert aero_key == aero._py_pool.engine_pool_id
    # The core resolves it back by the aerodrome family identity.
    fake.register_identity("aerodrome-v2", aero.address, aero_key)

    path_id = registry.register_path([(aero, False)])

    # The fake engine received the shared-core key + direction (no Solidly tag
    # — the engine derives the family from the BotState identity).
    assert fake.calls == [[(aero_key, False)]]
    assert isinstance(path_id, int)
