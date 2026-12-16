"""A local fake JSON-RPC endpoint that answers the latest/finalized head pair.

The read seams under test acquire ONE chain observation before they open
``SQLite``, so a test that exercises them needs an endpoint that answers
``eth_chainId`` and the two block tags — and nothing else. ``tag_reads`` is the
wire's own record of every block tag the endpoint was asked for, so a test can
assert how many observation reads a construction and its later calls performed.

Everything here stays on loopback: the suites that use it are offline.
"""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

DEFAULT_CHAIN = 8453
DEFAULT_HEAD = 20_000_000
DEFAULT_FINALIZED = DEFAULT_HEAD - 64


def _hex(value: int) -> str:
    return hex(value)


def _header(number: int) -> dict[str, str]:
    """Build the complete header alloy requires for one resolved tag.

    Every height carries a non-zero deterministic hash linked to its parent:
    hash(N) is word(N+1), and parentHash(N) is word(N) for N > 0 (which is
    hash(N-1)); block 0 keeps the zero parentHash its genesis linkage allows.
    """
    return {
        "number": _hex(number),
        "hash": "0x" + format(number + 1, "064x"),
        "parentHash": "0x" + format(number, "064x"),
        "sha3Uncles": "0x" + "11" * 32,
        "miner": "0x" + "ee" * 20,
        "stateRoot": "0x" + "22" * 32,
        "transactionsRoot": "0x" + "33" * 32,
        "receiptsRoot": "0x" + "44" * 32,
        "logsBloom": "0x" + "00" * 256,
        "difficulty": "0x0",
        "gasLimit": "0x1c9c380",
        "gasUsed": "0x0",
        "timestamp": "0x64",
        "extraData": "0x",
        "mixHash": "0x" + "55" * 32,
        "nonce": "0x0000000000000000",
        "totalDifficulty": "0x1",
        "size": "0x20a",
    }


class FakeHeadNode:
    """A JSON-RPC endpoint answering the latest/finalized pair, and nothing else."""

    def __init__(
        self,
        *,
        chain_id: int = DEFAULT_CHAIN,
        head: int = DEFAULT_HEAD,
        finalized: int = DEFAULT_FINALIZED,
    ) -> None:
        self.chain_id = chain_id
        self.tag_reads: list[str] = []
        self._heights = {"latest": head, "finalized": finalized}
        node = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                request = json.loads(self.rfile.read(length) or b"{}")
                payload = json.dumps(node._reply(request)).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *args: Any) -> None:
                """Keep the fake node off the test log."""

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def _reply(self, request: Any) -> Any:
        if isinstance(request, list):
            return [self._answer(item) for item in request]
        return self._answer(request)

    def _answer(self, request: dict[str, Any]) -> dict[str, Any]:
        method = request.get("method")
        if method == "eth_chainId":
            return {"jsonrpc": "2.0", "id": request.get("id"), "result": _hex(self.chain_id)}
        if method == "eth_getBlockByNumber":
            tag = (request.get("params") or [None])[0]
            self.tag_reads.append(str(tag))
            height = self._heights.get(str(tag))
            result = _header(height) if height is not None else None
            return {"jsonrpc": "2.0", "id": request.get("id"), "result": result}
        return {
            "jsonrpc": "2.0",
            "id": request.get("id"),
            "error": {"code": -32601, "message": f"the fake node serves no {method} answer"},
        }

    @property
    def url(self) -> str:
        """The loopback URL the endpoint serves on."""
        host, port = self._server.server_address[:2]
        return f"http://{host}:{port}"

    def close(self) -> None:
        """Stop serving: ``shutdown`` returns once the loop exits, so the join reaps it."""
        self._server.shutdown()
        self._server.server_close()
        self._thread.join()
