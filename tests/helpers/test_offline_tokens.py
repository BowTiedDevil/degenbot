"""The offline WBTC/WETH companions' ONE construction, pinned (characterization).

Three suites used to declare their own copy of the same two I/O-free tokens: the
V2 and V3 offline pool conftests and the ERC-20 offline suite. The copies agreed
on every field, so they collapse to one factory call per token; this pins those
fields so a future divergence lands here instead of in three places at once.
"""

from __future__ import annotations

from tests.constants import WBTC_ETH, WETH_ETH
from tests.helpers.erc20_factory import offline_wbtc_token, offline_weth_token


def test_the_offline_wbtc_companion_carries_the_shared_metadata(py_bot) -> None:
    wbtc = offline_wbtc_token(py_bot)
    assert wbtc.address == WBTC_ETH
    assert (wbtc.name, wbtc.symbol, wbtc.decimals) == ("Wrapped BTC", "WBTC", 8)


def test_the_offline_weth_companion_carries_the_shared_metadata(py_bot) -> None:
    weth = offline_weth_token(py_bot)
    assert weth.address == WETH_ETH
    assert (weth.name, weth.symbol, weth.decimals) == ("Wrapped Ether", "WETH", 18)


def test_the_offline_tokens_resolve_to_the_one_registered_companion(py_bot) -> None:
    """Registration is idempotent: the second ask answers the first ask's token."""
    assert offline_wbtc_token(py_bot) == offline_wbtc_token(py_bot)
    assert offline_weth_token(py_bot) == offline_weth_token(py_bot)
