"""Pathfinding-suite fixtures.

A boundary token id is a database fact, and this suite's offline searches
resolve it through one `DatabaseChainReader`: the reader acquires ONE chain
observation from the chain's configured request endpoint before it opens
`SQLite`, then answers both the id index and the protocol-sentinel ids from
that one cut.

The configured ambient endpoint names no reachable host, so the fixture below
points chain 1 at a loopback endpoint that answers the head pair. A test marked
`online_rpc` (the live `just test-fork` lane) keeps the configured real
endpoint instead.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from degenbot.types.chain import ChainId
from tests.helpers.fake_head_node import FakeHeadNode

if TYPE_CHECKING:
    from collections.abc import Callable, Iterator

    from pytest import FixtureRequest


@pytest.fixture(autouse=True)
def _loopback_chain_observation(
    request: FixtureRequest,
    governed_holder: Callable[[dict[str, str]], None],
) -> Iterator[None]:
    """Govern the offline suite's chain-1 endpoint onto a loopback head."""
    if request.node.get_closest_marker("online_rpc") is not None:
        yield
        return
    node = FakeHeadNode(chain_id=ChainId.ETH)
    governed_holder({f"DEGENBOT_RPC_HTTP_CHAINID_{int(ChainId.ETH)}": node.url})
    try:
        yield
    finally:
        node.close()
