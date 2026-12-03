"""Ordered endpoint selection for the test harness's node tiers.

A chain may declare several endpoints for one capability (a local node first for
latency, a public endpoint as an availability fallback). Selection walks them in
declared order and returns the first that answers ``eth_chainId`` with the
declared chain, so a downed or misconfigured endpoint demotes to the next
instead of failing the test.
"""

from __future__ import annotations

import json
import urllib.request
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from collections.abc import Sequence

PROBE_TIMEOUT_SECONDS = 5.0


class EndpointUnavailable(RuntimeError):
    """No candidate endpoint answered for the declared chain."""


def _probe_chain_id(uri: str, timeout: float) -> int:
    body = json.dumps(
        {"jsonrpc": "2.0", "id": 1, "method": "eth_chainId", "params": []},
    ).encode()
    request = urllib.request.Request(  # ruff: ignore[suspicious-url-open-usage] — harness endpoints are declared, not user input
        uri,
        data=body,
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=timeout) as response:  # ruff: ignore[suspicious-url-open-usage]
        payload = json.loads(response.read())
    result = payload.get("result")
    if not isinstance(result, str):
        msg = f"no chain id in the response: {payload!r}"
        raise TypeError(msg)
    return int(result, 16)


def first_reachable(
    candidates: Sequence[str],
    *,
    expected_chain_id: int,
    timeout: float = PROBE_TIMEOUT_SECONDS,
) -> str:
    """Return the first candidate answering ``eth_chainId`` with the declared chain.

    Candidates are tried in declared order. A connection failure, a transport
    error, or a chain id other than the declared one demotes that candidate; the
    pool refuses only once it is exhausted, naming every candidate and the
    reason it was rejected.

    Args:
        candidates: Endpoint URIs in preference order.
        expected_chain_id: The chain every candidate must serve.
        timeout: Per-candidate probe timeout in seconds.

    Returns:
        The first candidate URI that answered for ``expected_chain_id``.

    Raises:
        EndpointUnavailable: When no candidate answered for the declared chain.
    """
    if not candidates:
        msg = "no endpoint candidates declared"
        raise EndpointUnavailable(msg)

    failures: list[str] = []
    for uri in candidates:
        try:
            served = _probe_chain_id(uri, timeout)
        except (OSError, TypeError, ValueError) as exc:
            failures.append(f"{uri}: {exc}")
            continue
        if served != expected_chain_id:
            failures.append(f"{uri}: serves chain {served}, not {expected_chain_id}")
            continue
        return uri

    msg = f"no endpoint answered for chain {expected_chain_id}: " + "; ".join(failures)
    raise EndpointUnavailable(msg)
