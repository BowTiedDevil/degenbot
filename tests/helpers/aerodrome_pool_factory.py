"""Factory helper for I/O-free Aerodrome V2 pool construction in tests.

Every direct ``AerodromeV2Pool(...)`` construction in the test suite routes
through ``make_aerodrome_v2_pool`` so the ``Pool`` handle is wired through
``Bot.register_aerodrome_pool`` → ``get_pool`` → companion, matching the
``Bot.build_pool()`` flow (ADR-005 Aerodrome state port).

The fixture DERIVES its identity rather than declaring one: the address is the
EIP-1167 clone address the shipped Base Aerodrome V2 row produces for the
fixture's ``(token0, token1, stable)``, so the register-time guard MEASURES the
pair against that row. The clone families have no assumed derivation on any
chain — the shipping row is what names the implementation to clone — so a
declared address over an unshipped factory has no door to ride.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

from degenbot.aerodrome.functions import generate_aerodrome_v2_pool_address
from degenbot.aerodrome.pools import AerodromeV2Pool
from degenbot.checksum_cache import get_checksum_address
from degenbot.types.chain import ChainId
from tests.helpers.seam import Bot

if TYPE_CHECKING:
    from fractions import Fraction

    from degenbot.erc20 import Erc20Token

AERODROME_V2_BASE_CHAIN_ID = ChainId.BASE
AERODROME_V2_BASE_FACTORY = "0x420DD381b31aEf6683db6B902084cB0FFECe40Da"
AERODROME_V2_BASE_IMPLEMENTATION = "0xA4e46b4f701c62e14DF11B48dCe76A7d793CD6d7"


def derive_aerodrome_v2_pool_address(token0: str, token1: str, *, stable: bool) -> str:
    """The clone address the shipped Base row produces for this pair and flag."""
    return generate_aerodrome_v2_pool_address(
        deployer_address=AERODROME_V2_BASE_FACTORY,
        token_addresses=(token0, token1),
        implementation_address=AERODROME_V2_BASE_IMPLEMENTATION,
        stable=stable,
    )


def make_aerodrome_v2_pool(
    *,
    token0: Erc20Token,
    token1: Erc20Token,
    fee: Fraction,
    stable: bool,
    reserves_token0: int,
    reserves_token1: int,
    deployer_address: str | None = None,
    state_block: int = 0,
    py_bot: Bot | None = None,
    pool_class: type[AerodromeV2Pool] = AerodromeV2Pool,
) -> AerodromeV2Pool:
    """Construct an I/O-free Aerodrome V2 companion over a fresh Pool handle.

    Mints a fresh Base-chain ``Bot`` unless ``py_bot`` is injected, so each pool
    is isolated; registration is get-or-register (a same-identity re-build
    answers the EXISTING handle). A caller that wants to share one bot passes
    ``py_bot=`` on the Base chain, the only chain whose shipped row can measure
    an Aerodrome identity. Tokens must be registered in the same ``Bot``
    (ADR-006).
    """
    if py_bot is not None and py_bot.chain_id != AERODROME_V2_BASE_CHAIN_ID:
        message = (
            f"make_aerodrome_v2_pool derives its identity from the shipped Base row; "
            f"an injected bot on chain {py_bot.chain_id} has no row to measure it"
        )
        raise ValueError(message)
    bot = py_bot if py_bot is not None else Bot(AERODROME_V2_BASE_CHAIN_ID)
    address = get_checksum_address(
        derive_aerodrome_v2_pool_address(token0.address, token1.address, stable=stable)
    )

    for tok in (token0, token1):
        if bot.get_token(tok.address) is None:
            bot.register_token(tok.address, tok.name, tok.symbol, tok.decimals, tok.chain_id)

    variant = "aerodrome-v2-stable" if stable else "aerodrome-v2-volatile"
    pool_id, _ = bot.register_aerodrome_pool(
        address=address,
        token0=token0.address,
        token1=token1.address,
        factory=AERODROME_V2_BASE_FACTORY,
        variant=variant,
        stable=stable,
        fee_numer=fee.numerator,
        fee_denom=fee.denominator,
        token0_decimals=token0.decimals,
        token1_decimals=token1.decimals,
        reserve0=reserves_token0,
        reserve1=reserves_token1,
        update_block=state_block,
    )
    handle = bot.get_pool(pool_id)
    assert handle is not None, "register_aerodrome_pool returned no handle"

    pool = pool_class.from_handle(handle)
    if deployer_address is not None:
        pool.deployer_address = get_checksum_address(deployer_address)
    return pool


__all__ = [
    "AERODROME_V2_BASE_CHAIN_ID",
    "AERODROME_V2_BASE_FACTORY",
    "AERODROME_V2_BASE_IMPLEMENTATION",
    "derive_aerodrome_v2_pool_address",
    "make_aerodrome_v2_pool",
]
