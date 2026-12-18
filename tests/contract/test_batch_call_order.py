"""Contract.batch_call ordering: positional results survive latency inversion.

The async FFI contract runs its calls in parallel, so a completion-order
collection silently permutes results. A local JSON-RPC fake answers the first
call slowest (and the last immediately), then both the async seam and its sync
Python twin must still return each result at its call position.
"""

from __future__ import annotations

import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import TYPE_CHECKING, Any

import pytest

from degenbot.contract import Contract, get_function_selector
from tests.helpers.seam import AsyncContract

if TYPE_CHECKING:
    from collections.abc import Iterator

WETH_ADDRESS = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"

# (function signature, decoded uint value, response delay in seconds). The first
# call is the slowest so completion order is the reverse of call order.
_CALLS: tuple[tuple[str, int, float], ...] = (
    ("first() returns (uint256)", 1, 0.25),
    ("second() returns (uint256)", 2, 0.125),
    ("third() returns (uint256)", 3, 0.0),
)

_EXPECTED = [[str(value)] for _signature, value, _delay in _CALLS]


class _LatencyInvertedRpc:
    """A loopback JSON-RPC endpoint whose eth_call latency is keyed by selector."""

    def __init__(self, responses: dict[str, tuple[float, int]]) -> None:
        self._responses = responses
        node = self

        class Handler(BaseHTTPRequestHandler):
            # HTTP/1.0 closes each connection after one response, so concurrent
            # eth_calls are served on independent threads without keep-alive state.
            protocol_version = "HTTP/1.0"

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                request = json.loads(self.rfile.read(length) or b"{}")
                if isinstance(request, list):
                    reply: Any = [node._answer(item) for item in request]
                else:
                    reply = node._answer(request)
                payload = json.dumps(reply).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *args: Any) -> None:
                """Keep the fake endpoint off the test log."""

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def _answer(self, request: dict[str, Any]) -> dict[str, Any]:
        request_id = request.get("id")
        if request.get("method") != "eth_call":
            return {
                "jsonrpc": "2.0",
                "id": request_id,
                "error": {"code": -32601, "message": "only eth_call is served"},
            }
        params = request.get("params") or []
        call = params[0] if params else {}
        data = str(call.get("data") or call.get("input") or "")
        selector = data[2:10].lower() if data.startswith("0x") else data[:8].lower()
        delay, value = self._responses[selector]
        if delay:
            time.sleep(delay)
        return {
            "jsonrpc": "2.0",
            "id": request_id,
            "result": "0x" + format(value, "064x"),
        }

    @property
    def url(self) -> str:
        host, port = self._server.server_address[:2]
        return f"http://{host}:{port}"

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join()


@pytest.fixture
def latency_inverted_rpc() -> Iterator[_LatencyInvertedRpc]:
    responses = {
        get_function_selector(signature.split(" returns", 1)[0]).hex(): (delay, value)
        for signature, value, delay in _CALLS
    }
    server = _LatencyInvertedRpc(responses)
    try:
        yield server
    finally:
        server.close()


def _batch_requests() -> list[tuple[str, list[str]]]:
    return [(signature, []) for signature, _value, _delay in _CALLS]


@pytest.mark.asyncio
async def test_async_batch_call_returns_results_in_call_order(
    latency_inverted_rpc: _LatencyInvertedRpc,
) -> None:
    contract = await AsyncContract.create(WETH_ADDRESS, provider_url=latency_inverted_rpc.url)
    results = await contract.batch_call(_batch_requests())
    assert results == _EXPECTED


@pytest.mark.asyncio
async def test_sync_and_async_batch_call_agree_on_call_order(
    latency_inverted_rpc: _LatencyInvertedRpc,
) -> None:
    sync_contract = Contract(WETH_ADDRESS, provider_url=latency_inverted_rpc.url)
    sync_results = sync_contract.batch_call(_batch_requests())

    async_contract = await AsyncContract.create(WETH_ADDRESS, provider_url=latency_inverted_rpc.url)
    async_results = await async_contract.batch_call(_batch_requests())

    assert sync_results == _EXPECTED
    assert async_results == sync_results
