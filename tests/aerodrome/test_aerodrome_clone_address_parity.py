"""Aerodrome EIP-1167 clone-address derivation — Rust↔Python parity gate.

The Aerodrome V2/V3 deterministic pool-address derivation
(a CREATE2 deployment of an EIP-1167 minimal proxy of a master
implementation contract, the salt keyed on ``stable`` (V2) /
``tick_spacing`` (V3)) is ported to the pure-Rust
``degenbot_uniswap::create2`` leaf and exposed as the
``degenbot._ffi.compute_aerodrome_v2_pool_address`` /
``compute_aerodrome_v3_pool_address`` pyfunctions.

Per the parity gate (`docs/architecture/parity-gate.md`), this module asserts byte-for-byte
agreement between the Rust pyfunctions and the Python parity oracle
(``aerodrome.functions.generate_aerodrome_*``) over a Base-deployment
fixture corpus. The Rust ``#[cfg(test)]`` corpus pins the same fixtures
in-repo; this is the Python-side gate proving the FFI seam lands the right
value.
"""

from __future__ import annotations

import pathlib

import pytest

from degenbot.abi import encode as abi_encode
from degenbot.aerodrome.functions import (
    generate_aerodrome_v2_pool_address,
    generate_aerodrome_v3_pool_address,
)
from degenbot.bot import Bot as DriverBot
from degenbot.builders.construction import PoolConstructionRequest
from degenbot.provider import OfflineProvider
from degenbot.provider.call_helpers import encode_function_calldata
from tests.helpers.erc20_factory import make_erc20
from tests.helpers.seam import (
    Bot,
    compute_aerodrome_v2_pool_address,
    compute_aerodrome_v3_pool_address,
)

AERODROME_V2_DEPLOYER = "0x420DD381b31aEf6683db6B902084cB0FFECe40Da"
AERODROME_V2_IMPLEMENTATION = "0xA4e46b4f701c62e14DF11B48dCe76A7d793CD6d7"
AERODROME_V3_DEPLOYER = "0x5e7BB104d84c7CB9B682AaC2F3d509f5F406809A"
AERODROME_V3_IMPLEMENTATION = "0xeC8E5342B19977B4eF8892e02D8DAEcfa1315831"

BASE_WETH = "0x4200000000000000000000000000000000000006"
BASE_AERO = "0x940181a94a35a4569e4529a3cdfb74e38fd98631"
BASE_USDC = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA20429"
BASE_DAI = "0x50c5725949A6F0c72E6C4a641F24049A9Ee73273"
BASE_TBTC = "0x236aa50979D5f3De3Bd1Eeb40E81137F22ab794b"
BASE_USDBC = "0xd9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA"


V2_CASES: list[tuple[str, str, bool]] = [
    (BASE_WETH, BASE_AERO, False),  # the on-chain volatile AERO/WETH pool
    (BASE_AERO, BASE_WETH, False),  # reversed token order (must match)
    (BASE_USDC, BASE_DAI, True),  # stable
    (BASE_DAI, BASE_USDC, True),  # stable reversed
    (BASE_USDC, BASE_WETH, False),
    (BASE_USDC, BASE_WETH, True),
    (BASE_TBTC, BASE_USDBC, False),  # the on-chain volatile tBTC/USDBc pool
]


V3_CASES: list[tuple[str, str, int]] = [
    (BASE_WETH, BASE_AERO, 200),  # the on-chain Slipstream AERO/WETH 200 pool
    (BASE_AERO, BASE_WETH, 200),  # reversed token order (must match)
    (BASE_USDC, BASE_WETH, 100),
    (BASE_DAI, BASE_USDC, 1),
    (BASE_AERO, BASE_DAI, 10_000),
]


@pytest.mark.parametrize(("t0", "t1", "stable"), V2_CASES)
def test_v2_rust_matches_python_oracle(t0: str, t1: str, *, stable: bool) -> None:
    py = generate_aerodrome_v2_pool_address(
        deployer_address=AERODROME_V2_DEPLOYER,
        token_addresses=(t0, t1),
        implementation_address=AERODROME_V2_IMPLEMENTATION,
        stable=stable,
    )
    rs = compute_aerodrome_v2_pool_address(
        AERODROME_V2_DEPLOYER,
        t0,
        t1,
        stable=stable,
        implementation_address=AERODROME_V2_IMPLEMENTATION,
    )
    assert rs == py, f"V2 {t0}/{t1} stable={stable}: rust={rs} py={py}"


@pytest.mark.parametrize(("t0", "t1", "tick_spacing"), V3_CASES)
def test_v3_rust_matches_python_oracle(t0: str, t1: str, tick_spacing: int) -> None:
    py = generate_aerodrome_v3_pool_address(
        deployer_address=AERODROME_V3_DEPLOYER,
        token_addresses=(t0, t1),
        implementation_address=AERODROME_V3_IMPLEMENTATION,
        tick_spacing=tick_spacing,
    )
    rs = compute_aerodrome_v3_pool_address(
        AERODROME_V3_DEPLOYER,
        t0,
        t1,
        tick_spacing,
        AERODROME_V3_IMPLEMENTATION,
    )
    assert rs == py, f"V3 {t0}/{t1} ts={tick_spacing}: rust={rs} py={py}"


def test_v2_known_onchain_address() -> None:
    # Pins the real on-chain BASE_AERO_WETH_V2 pool (matches the Rust
    # #[cfg(test)] fixture in degenbot-uniswap/src/create2.rs).
    assert (
        compute_aerodrome_v2_pool_address(
            AERODROME_V2_DEPLOYER,
            BASE_WETH,
            BASE_AERO,
            stable=False,
            implementation_address=AERODROME_V2_IMPLEMENTATION,
        )
        == "0x7f670f78B17dEC44d5Ef68a48740b6f8849cc2e6"
    )


def test_v2_known_onchain_address_tbtc_usdbc() -> None:
    # Pins the real on-chain Base tBTC/USDBc V2 volatile pool.
    assert (
        generate_aerodrome_v2_pool_address(
            deployer_address=AERODROME_V2_DEPLOYER,
            token_addresses=(BASE_TBTC, BASE_USDBC),
            implementation_address=AERODROME_V2_IMPLEMENTATION,
            stable=False,
        )
        == "0x723AEf6543aecE026a15662Be4D3fb3424D502A9"
    )


def test_v3_known_onchain_address() -> None:
    # Pins the real on-chain BASE_AERO_WETH_V3 Slipstream pool (ts=200).
    assert (
        compute_aerodrome_v3_pool_address(
            AERODROME_V3_DEPLOYER,
            BASE_WETH,
            BASE_AERO,
            200,
            AERODROME_V3_IMPLEMENTATION,
        )
        == "0x82321f3BEB69f503380D6B233857d5C43562e2D0"
    )


def test_bytes_inputs_match_hex_inputs() -> None:
    # The delegation preserves the original bytes-based contract: a
    # str|bytes input pair must produce the same address as the hex-string
    # form. Regression guard for the `str(bytes)` cast that would yield a
    # `"b'...'""` parse failure.
    from_hex = generate_aerodrome_v2_pool_address(
        deployer_address=AERODROME_V2_DEPLOYER,
        token_addresses=(BASE_WETH, BASE_AERO),
        implementation_address=AERODROME_V2_IMPLEMENTATION,
        stable=False,
    )
    from_bytes_deployer = generate_aerodrome_v2_pool_address(
        deployer_address=bytes.fromhex(AERODROME_V2_DEPLOYER[2:]),
        token_addresses=(
            bytes.fromhex(BASE_WETH[2:]),
            bytes.fromhex(BASE_AERO[2:]),
        ),
        implementation_address=bytes.fromhex(AERODROME_V2_IMPLEMENTATION[2:]),
        stable=False,
    )
    assert from_bytes_deployer == from_hex
    assert from_hex == "0x7f670f78B17dEC44d5Ef68a48740b6f8849cc2e6"


#: The real on-chain Base Aerodrome V2 volatile AERO/WETH pair — the clone
#: address the shipped Base row derives for (BASE_WETH, BASE_AERO, volatile).
AERODROME_V2_WETH_AERO_POOL = "0x7f670f78B17dEC44d5Ef68a48740b6f8849cc2e6"


def _register_weth_aero_v2(bot: Bot) -> tuple[int, str]:
    """Register the real Base AERO/WETH volatile pair; answer (pool id, standing)."""
    return bot.register_aerodrome_pool(
        address=AERODROME_V2_WETH_AERO_POOL,
        token0=BASE_WETH,
        token1=BASE_AERO,
        factory=AERODROME_V2_DEPLOYER,
        variant="aerodrome-v2-volatile",
        stable=False,
        fee_numer=3,
        fee_denom=1000,
        token0_decimals=18,
        token1_decimals=18,
        reserve0=1,
        reserve1=1,
        update_block=0,
    )


class TestRegisterTimeVerification:
    """register_aerodrome_pool recomputes the EIP-1167 address and rejects a mismatch.

    The Fork-A parity gap for Aerodrome: registering against the real
    Base factory verifies the declared address against the JSON-sourced deployer
    + implementation, and a factory no shipped row names is REFUSED.
    """

    def test_correct_address_accepts(self) -> None:
        bot = Bot(chain_id=8453)  # Base — where the Aerodrome factory lives
        # The real on-chain BASE_AERO_WETH_V2 volatile pool — recomputed by the
        # Rust verify path from the JSON deployer + implementation.
        pool_id, standing = _register_weth_aero_v2(bot)
        assert pool_id >= 0
        assert standing == "verified", (
            "the shipped Base row reproduced the pair, so the guard MEASURED this "
            f"clone identity; got standing {standing!r}"
        )

    def test_wrong_address_is_rejected(self) -> None:
        bot = Bot(chain_id=8453)
        with pytest.raises(ValueError, match="CREATE2"):
            bot.register_aerodrome_pool(
                address="0x0000000000000000000000000000000000000001",  # wrong
                token0=BASE_WETH,
                token1=BASE_AERO,
                factory=AERODROME_V2_DEPLOYER,
                variant="aerodrome-v2-volatile",
                stable=False,
                fee_numer=3,
                fee_denom=1000,
                token0_decimals=18,
                token1_decimals=18,
                reserve0=1,
                reserve1=1,
                update_block=0,
            )

    def test_an_ad_hoc_factory_cannot_be_verified(self) -> None:
        # No shipped row names an ad-hoc factory, so there is no implementation
        # to derive a clone address from: the EIP-1167 door refuses on EVERY
        # chain. The offline placeholder is not a carve-out — a clone identity
        # there is as unmeasurable as on a real network.
        def register(bot: Bot) -> int:
            return bot.register_aerodrome_pool(
                address="0x0000000000000000000000000000000000000001",
                token0=BASE_WETH,
                token1=BASE_AERO,
                factory="0x" + "ab" * 20,
                variant="aerodrome-v2-volatile",
                stable=False,
                fee_numer=3,
                fee_denom=1000,
                token0_decimals=18,
                token1_decimals=18,
                reserve0=1,
                reserve1=1,
                update_block=0,
            )[0]

        for chain_id in (0, 1, 8453):
            with pytest.raises(ValueError, match="cannot be verified"):
                register(Bot(chain_id=chain_id))


def _aerodrome_v2_offline_provider(block: int = 30_000_000) -> OfflineProvider:
    """A one-block recording serving the Base AERO/WETH volatile pair's reads.

    The core's construction probe (`slot0()` reverts, `getReserves()` answers),
    the immutable batch, the pool's own `stable()` answer, the factory's fee for
    it, and both tokens' decimals: exactly what ``Bot.build_pool`` reads for
    this identity, so the build runs the production path with no network.
    """

    def call(prototype: str, arguments: list[object] | None = None) -> str:
        return "0x" + encode_function_calldata(prototype, arguments).hex()

    pool = AERODROME_V2_WETH_AERO_POOL.lower()
    factory = AERODROME_V2_DEPLOYER.lower()
    calls = {
        f"{pool}:{call('factory()')}": abi_encode(
            types=["address"], args=[AERODROME_V2_DEPLOYER]
        ).hex(),
        f"{pool}:{call('token0()')}": abi_encode(types=["address"], args=[BASE_WETH]).hex(),
        f"{pool}:{call('token1()')}": abi_encode(types=["address"], args=[BASE_AERO]).hex(),
        f"{pool}:{call('getReserves()')}": abi_encode(
            types=["uint112", "uint112", "uint32"], args=[10**18, 10**18, 0]
        ).hex(),
        f"{pool}:{call('stable()')}": abi_encode(types=["bool"], args=[False]).hex(),
        f"{pool}:{call('slot0()')}": None,
        f"{factory}:{call('getFee(address,bool)', [AERODROME_V2_WETH_AERO_POOL, False])}": (
            abi_encode(types=["uint256"], args=[30]).hex()
        ),
    }
    for token in (BASE_WETH, BASE_AERO):
        calls[f"{token.lower()}:{call('decimals()')}"] = abi_encode(
            types=["uint8"], args=[18]
        ).hex()
    return OfflineProvider(
        chain_id=8453,
        blocks={
            str(block): {
                "timestamp": 1_700_000_000,
                "calls": calls,
                "code": {},
            }
        },
    )


class TestConstructionStanding:
    """The standing crosses the CONSTRUCTION door, not only the guarded verb.

    A Python-driven bot never calls the register verbs — it builds every pool
    through `construct_pool`, which runs the same identity guard inside the
    core builder. The standing that guard minted is the answer to "is this
    clone MEASURED or admitted", so an operator must be able to read it off the
    construction answer and off the pool handle. Without it, a measured clone
    and an assumed identity are the same opaque pool id.
    """

    def test_a_fresh_construction_answers_the_standing_its_builder_minted(self) -> None:
        """The door carries the BUILDER's standing, never a registry recompute.

        Nothing is registered before this build runs, so the only standing the
        answer can name is the one the address guard minted while constructing:
        discarding the builder's standing from the construction arm (route.rs's
        `standing: Some(standing)`) leaves this assertion red. The registered
        twin below cannot guard that drop — it reads a standing the registry
        recomputes from a declaration that is already on record.
        """
        bot = Bot(chain_id=8453)  # Base — where the Aerodrome row lives
        bot.attach_construction_io(_aerodrome_v2_offline_provider().to_alloy_provider(), None)

        outcome = bot.construct_pool(
            PoolConstructionRequest.aerodrome_v2(
                AERODROME_V2_WETH_AERO_POOL,
                factory=AERODROME_V2_DEPLOYER,
            )
        )

        assert outcome.standing == "verified", (
            "the shipped Base row reproduced the pair, so the build's guard MEASURED "
            f"this clone identity; got standing {outcome.standing!r}"
        )
        assert outcome.pool.standing == "verified", (
            "the constructed handle answers the standing the build registered; got "
            f"{outcome.pool.standing!r}"
        )

    def test_a_registered_pool_answers_the_same_standing_through_the_door(self) -> None:
        """The registry-GET arm agrees with the register verb that ran before it."""
        bot = Bot(chain_id=8453)  # Base — where the Aerodrome row lives
        pool_id, verb_standing = _register_weth_aero_v2(bot)
        assert verb_standing == "verified"

        outcome = bot.construct_pool(
            PoolConstructionRequest.aerodrome_v2(
                AERODROME_V2_WETH_AERO_POOL,
                factory=AERODROME_V2_DEPLOYER,
            )
        )
        assert outcome.pool_id == pool_id, "the door answers the registered pool"
        assert outcome.standing == "verified", (
            "the construction door must answer the standing the same guard "
            f"minted for the register verb; got {outcome.standing!r}"
        )

        handle = bot.get_pool(pool_id)
        assert handle.standing == "verified", (
            f"the pool handle must answer its standing; got {handle.standing!r}"
        )

    def test_a_pool_built_from_chain_reads_answers_its_standing(
        self, tmp_path: pathlib.Path
    ) -> None:
        """The driver's production build answers the standing, with no network."""
        bot = DriverBot(
            database=str(tmp_path / "test.db"),
            chain_id=8453,
            provider=_aerodrome_v2_offline_provider(),
        )
        for address, symbol in ((BASE_WETH, "WETH"), (BASE_AERO, "AERO")):
            bot.tokens.add(
                token_address=address,
                chain_id=8453,
                token=make_erc20(
                    bot._py_bot,
                    address,
                    chain_id=8453,
                    name=symbol,
                    symbol=symbol,
                    decimals=18,
                ),
            )

        pool = bot.build_pool(AERODROME_V2_WETH_AERO_POOL)

        assert pool.standing == "verified", (
            "a pool BUILT from on-chain reads must answer the standing its guard "
            f"minted; got {pool.standing!r}"
        )
