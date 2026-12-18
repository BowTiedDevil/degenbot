"""Head-pinned JSON-RPC recording proxy shared by the cassette recorders.

One implementation of the forwarder both recorders drive: a pinned
`eth_blockNumber`, block-tag rewriting, optional request pacing, retry on
transport errors, non-revert node-error classification, header prefetch, and
the recorded request/response ledger.
"""

from __future__ import annotations

import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any
from urllib.error import URLError
from urllib.request import Request, urlopen

# Pin spellings the proxy rewrites to the scenario's block before forwarding.
TAGS = {"latest", "pending", "safe", "finalized", "earliest"}
# `eth_call` / `eth_getCode` / `eth_getBalance` take `[target, block]`;
# `eth_getBlockByNumber` takes `[block, full]`.
BLOCK_INDEX = {
    "eth_call": 1,
    "eth_getCode": 1,
    "eth_getBalance": 1,
    "eth_getBlockByNumber": 0,
}
RETRIES = 8
# geth-family JSON-RPC error code for an execution revert.
REVERT_ERROR_CODE = 3


def fetch(upstream: str, body: bytes, pace_s: float = 0.25) -> bytes:
    """POST one JSON-RPC body upstream, paced and retried on transport errors."""
    last: Exception | None = None
    for attempt in range(RETRIES):
        if pace_s > 0:
            time.sleep(pace_s)
        try:
            req = Request(  # ruff: ignore[suspicious-url-open-usage] -- operator-configured RPC endpoint over https
                upstream,
                data=body,
                # The public gateways reject the urllib default agent.
                headers={"Content-Type": "application/json", "User-Agent": "degenbot-recorder/1"},
            )
            with urlopen(req, timeout=60) as response:  # ruff: ignore[suspicious-url-open-usage]
                return response.read()
        except (URLError, TimeoutError, OSError) as exc:
            last = exc
            time.sleep(0.5 * (attempt + 1))
    assert last is not None
    raise last


def classify_error(response: dict[str, Any]) -> None:
    """Fail loud on a node error that is not a contract revert.

    A revert is corpus truth (recorded as `null`); every other error is a
    fixture gap (endpoint weather, missing archive state) and must not be
    stored as chain truth.
    """
    error = response.get("error")
    if error is None:
        return
    message = str(error.get("message", "")).strip().lower()
    is_execution_revert = message == "execution reverted" or message.startswith((
        "execution reverted:",
        "execution reverted (",
    ))
    if error.get("code") == REVERT_ERROR_CODE or is_execution_revert:
        return
    msg = f"node error that is not a contract revert: {error!r}"
    raise RuntimeError(msg)


def resolve_block(tag: object, pin: int) -> int:
    """Resolve a block tag or number to its integer height under `pin`."""
    if tag is None or tag in TAGS:
        return pin
    if isinstance(tag, str) and tag.startswith("0x"):
        return int(tag, 16)
    return int(tag)  # type: ignore[arg-type]


class RecordingProxy:
    """Recording HTTP proxy: pin the head, forward paced, keep the ledger."""

    def __init__(self, upstream: str, pin: int, pace_s: float = 0.25) -> None:
        """Create a proxy that pins the head at `pin`."""
        self.upstream = upstream
        self.pin = pin
        self.pace_s = pace_s
        self.entries: list[tuple[str, list, dict]] = []
        self._headers: set[int] = set()
        self._lock = threading.Lock()
        self._server: ThreadingHTTPServer | None = None

    def _ensure_header(self, number: int) -> None:
        with self._lock:
            if number in self._headers:
                return
            self._headers.add(number)
        header_request = {
            "jsonrpc": "2.0",
            "id": 0,
            "method": "eth_getBlockByNumber",
            "params": [hex(number), False],
        }
        response = json.loads(
            fetch(self.upstream, json.dumps(header_request).encode(), self.pace_s)
        )
        classify_error(response)
        if response.get("result") is None:
            msg = f"archive node returned no block header for {number}: {response}"
            raise RuntimeError(msg)
        with self._lock:
            self.entries.append(("eth_getBlockByNumber", header_request["params"], response))

    def _respond(self, request: dict) -> dict:
        method = request.get("method")
        if method == "eth_blockNumber":
            return {"jsonrpc": "2.0", "id": request.get("id"), "result": hex(self.pin)}
        params = request.get("params")
        if isinstance(params, list) and method in BLOCK_INDEX:
            idx = BLOCK_INDEX[method]
            if len(params) > idx and (params[idx] is None or params[idx] in TAGS):
                params[idx] = hex(self.pin)
            if method != "eth_getBlockByNumber" and len(params) > idx:
                self._ensure_header(resolve_block(params[idx], self.pin))
        response = json.loads(fetch(self.upstream, json.dumps(request).encode(), self.pace_s))
        classify_error(response)
        with self._lock:
            self.entries.append((method, params, response))
        return response

    def _make_handler(self) -> type[BaseHTTPRequestHandler]:
        recorder = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args: object) -> None:
                pass

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", 0))
                sent = json.loads(self.rfile.read(length))
                batch = isinstance(sent, list)
                responses = [recorder._respond(rq) for rq in (sent if batch else [sent])]
                out = json.dumps(responses if batch else responses[0]).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(out)))
                self.end_headers()
                self.wfile.write(out)

        return Handler

    def __enter__(self) -> str:
        self._server = ThreadingHTTPServer(("127.0.0.1", 0), self._make_handler())
        threading.Thread(target=self._server.serve_forever, daemon=True).start()
        return f"http://127.0.0.1:{self._server.server_address[1]}"

    def __exit__(self, *_exc: object) -> None:
        assert self._server is not None
        self._server.shutdown()

    def fetch_block_timestamp(self) -> None:
        """Record the pin's own block header (the corpus timestamp source)."""
        self._respond({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_getBlockByNumber",
            "params": [hex(self.pin), False],
        })
