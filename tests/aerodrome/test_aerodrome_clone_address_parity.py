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

import pytest

from degenbot.aerodrome.functions import (
    generate_aerodrome_v2_pool_address,
    generate_aerodrome_v3_pool_address,
)
from tests.helpers.seam import (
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


class TestRegisterTimeVerification:
    """register_aerodrome_pool recomputes the EIP-1167 address and rejects a mismatch.

    The Fork-A parity gap for Aerodrome: registering against the real
    Base factory verifies the declared address against the JSON-sourced deployer
    + implementation. Non-JSON factories skip verification.
    """

    def test_correct_address_accepts(self) -> None:
        from tests.helpers.seam import Bot

        bot = Bot(chain_id=8453)  # Base — where the Aerodrome factory lives
        # The real on-chain BASE_AERO_WETH_V2 volatile pool — recomputed by the
        # Rust verify path from the JSON deployer + implementation.
        pool_id = bot.register_aerodrome_pool(
            address="0x7f670f78B17dEC44d5Ef68a48740b6f8849cc2e6",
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
        assert pool_id >= 0

    def test_wrong_address_is_rejected(self) -> None:
        import pytest

        from tests.helpers.seam import Bot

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
        # No shipped row names an ad-hoc factory, so its identity rides the
        # assumed-hash door: admitted on the offline placeholder scope, refused
        # on a real network where no assumed hash is admitted.
        from tests.helpers.seam import Bot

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
            )

        assert register(Bot(chain_id=0)) >= 0
        with pytest.raises(ValueError, match="cannot be verified"):
            register(Bot(chain_id=8453))
