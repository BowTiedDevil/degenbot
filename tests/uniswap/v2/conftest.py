"""Fixtures for Uniswap V2 offline tests.

These fixtures provide offline-compatible pool objects that can be used without requiring a live
RPC connection.
"""

from pathlib import Path

import pytest

from degenbot.erc20.erc20 import Erc20Token
from degenbot.provider import AlloyProvider, OfflineProvider
from degenbot.provider.call_helpers import encode_function_calldata, raw_call
from degenbot.uniswap.v2_liquidity_pool import UniswapV2Pool
from tests.constants import UNISWAP_V2_FACTORY_ETH, UNISWAP_V2_WBTC_WETH_POOL
from tests.helpers.erc20_factory import offline_wbtc_token, offline_weth_token
from tests.helpers.seam import Bot
from tests.helpers.v2_pool_factory import make_v2_pool

# Path to recorded chain data
CHAIN_DATA_PATH = Path(__file__).parent.parent.parent / "fixtures" / "chain_data"

UNISWAP_V2_FACTORY_POOL_INIT_HASH = (
    "0x96e8ac4277198ff8b6f785478aa9a39f403cb768dd02cbee326c3e7da348845f"
)

V2_BLOCK_NUMBER = 24945920


@pytest.fixture
def py_bot() -> Bot:
    """Provide this test's Python ``Bot``, constructed lazily on first use.

    Built on first request instead of at import/collection time: a module-level
    ``Bot()`` minted a live, I/O-owning engine in every xdist worker before any
    test ran. One engine per TEST, because the engine owns mutable Rust
    registrations (tokens, pools, cached balances) and a shared one would carry
    one test's registrations into the next.
    """
    return Bot()


@pytest.fixture
def offline_provider() -> OfflineProvider:
    """Provide an offline provider with recorded chain data."""
    data_file = CHAIN_DATA_PATH / "1" / f"block_{V2_BLOCK_NUMBER}.json"

    return OfflineProvider.from_json_file(data_file)


@pytest.fixture
def offline_adapter(offline_provider: OfflineProvider) -> AlloyProvider:
    """Provide a AlloyProvider wrapping the offline provider."""
    return offline_provider


@pytest.fixture
def offline_wbtc(offline_wbtc_weth_v2_pool: UniswapV2Pool) -> Erc20Token:
    """Get WBTC token from the offline pool."""
    return offline_wbtc_weth_v2_pool.token0


@pytest.fixture
def offline_weth(offline_wbtc_weth_v2_pool: UniswapV2Pool) -> Erc20Token:
    """Get WETH token from the offline pool."""
    return offline_wbtc_weth_v2_pool.token1


@pytest.fixture
def offline_wbtc_weth_v2_pool(offline_adapter: AlloyProvider, py_bot: Bot) -> UniswapV2Pool:
    """Provide WBTC-WETH V2 pool using offline provider."""
    wbtc = offline_wbtc_token(py_bot)
    weth = offline_weth_token(py_bot)

    # Fetch reserves from offline provider
    (reserves0, reserves1, *_) = raw_call(
        offline_adapter,
        address=UNISWAP_V2_WBTC_WETH_POOL,
        calldata=encode_function_calldata(
            function_prototype="getReserves()",
            function_arguments=None,
        ),
        return_types=["uint112", "uint112", "uint32"],
        block_identifier=V2_BLOCK_NUMBER,
    )

    return make_v2_pool(
        address=UNISWAP_V2_WBTC_WETH_POOL,
        chain_id=1,
        state_block=V2_BLOCK_NUMBER,
        init_hash=UNISWAP_V2_FACTORY_POOL_INIT_HASH,
        token0=wbtc,
        token1=weth,
        factory=UNISWAP_V2_FACTORY_ETH,
        fee_token0=UniswapV2Pool.FEE,
        fee_token1=UniswapV2Pool.FEE,
        reserves_token0=reserves0,
        reserves_token1=reserves1,
    )
