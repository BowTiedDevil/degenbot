"""Endpoint-pool selection: the first reachable, correctly-chained candidate wins.

The Base harness declares two tiers (a local node first for latency, the
official endpoint as an availability fallback). Head-only tests must survive the
local node being down, so selection walks candidates in declared order and
refuses only when none can answer for the declared chain.
"""

from __future__ import annotations

import json
import socket
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import TYPE_CHECKING, Any

import pytest

from tests import conftest as harness
from tests.helpers.endpoint_pool import EndpointUnavailable, first_reachable

if TYPE_CHECKING:
    from collections.abc import Iterator

BASE_CHAIN_ID = 8453


class _FakeNode:
    """An HTTP node whose only interesting answer is ``eth_chainId``."""

    def __init__(self, chain_id: int) -> None:
        self.chain_id = chain_id
        node = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                request = json.loads(self.rfile.read(length) or b"{}")
                payload = json.dumps({
                    "jsonrpc": "2.0",
                    "id": request.get("id", 1),
                    "result": hex(node.chain_id),
                }).encode()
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

    @property
    def url(self) -> str:
        host, port = self._server.server_address[:2]
        return f"http://{host}:{port}"

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)


def _refusing_url() -> str:
    """A URL whose port was bound then closed, so a connect is refused."""
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return f"http://127.0.0.1:{port}"


@pytest.fixture
def node() -> Iterator[_FakeNode]:
    fake = _FakeNode(BASE_CHAIN_ID)
    yield fake
    fake.close()


def test_first_candidate_wins_when_it_answers(node: _FakeNode) -> None:
    assert first_reachable((node.url, _refusing_url()), expected_chain_id=BASE_CHAIN_ID) == node.url


def test_falls_through_to_the_next_candidate(node: _FakeNode) -> None:
    assert first_reachable((_refusing_url(), node.url), expected_chain_id=BASE_CHAIN_ID) == node.url


def test_wrong_chain_candidate_is_skipped(node: _FakeNode) -> None:
    wrong = _FakeNode(1)
    try:
        assert first_reachable((wrong.url, node.url), expected_chain_id=BASE_CHAIN_ID) == node.url
    finally:
        wrong.close()


def test_all_candidates_unavailable_names_every_candidate() -> None:
    first, second = _refusing_url(), _refusing_url()
    with pytest.raises(EndpointUnavailable) as refusal:
        first_reachable((first, second), expected_chain_id=BASE_CHAIN_ID)
    message = str(refusal.value)
    assert first in message
    assert second in message


def test_only_a_wrong_chain_names_the_served_chain() -> None:
    wrong = _FakeNode(1)
    try:
        with pytest.raises(EndpointUnavailable) as refusal:
            first_reachable((wrong.url,), expected_chain_id=BASE_CHAIN_ID)
        message = str(refusal.value)
        assert str(BASE_CHAIN_ID) in message
        assert "serves chain 1" in message
    finally:
        wrong.close()


def test_empty_pool_is_refused() -> None:
    with pytest.raises(EndpointUnavailable):
        first_reachable((), expected_chain_id=BASE_CHAIN_ID)


def test_parse_endpoint_list_preserves_declared_order() -> None:
    assert harness.parse_endpoint_list("KEY", " http://a , ws://b ,, ") == (
        "http://a",
        "ws://b",
    )


def test_parse_endpoint_list_refuses_an_empty_list() -> None:
    with pytest.raises(ValueError, match="declares no endpoint"):
        harness.parse_endpoint_list("KEY", " , ")


def test_a_chain_capability_reads_its_declared_binding() -> None:
    assert (
        harness.endpoint_candidates(harness.BASE_CHAIN_ID, harness.CAPABILITY_HEAD)
        == harness.TEST_BASE_HEAD_NODE_URIS
    )
    assert (
        harness.endpoint_candidates(harness.ARBITRUM_CHAIN_ID, harness.CAPABILITY_HISTORY)
        == harness.TEST_ARBITRUM_HISTORY_NODE_URIS
    )


def _serve_base_head(monkeypatch: pytest.MonkeyPatch, candidates: tuple[str, ...]) -> None:
    monkeypatch.setitem(
        harness._CAPABILITY_LISTS,
        (harness.BASE_CHAIN_ID, harness.CAPABILITY_HEAD),
        candidates,
    )
    harness.first_reachable_endpoint.cache_clear()


def test_the_first_answering_candidate_wins(
    monkeypatch: pytest.MonkeyPatch,
    node: _FakeNode,
) -> None:
    _serve_base_head(monkeypatch, (node.url, _refusing_url()))
    try:
        assert (
            harness.first_reachable_endpoint(harness.BASE_CHAIN_ID, harness.CAPABILITY_HEAD)
            == node.url
        )
    finally:
        harness.first_reachable_endpoint.cache_clear()


def test_a_downed_leading_candidate_demotes(
    monkeypatch: pytest.MonkeyPatch,
    node: _FakeNode,
) -> None:
    _serve_base_head(monkeypatch, (_refusing_url(), node.url))
    try:
        assert (
            harness.first_reachable_endpoint(harness.BASE_CHAIN_ID, harness.CAPABILITY_HEAD)
            == node.url
        )
    finally:
        harness.first_reachable_endpoint.cache_clear()
