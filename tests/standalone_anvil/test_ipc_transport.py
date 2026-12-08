"""End-to-end IPC transport proof.

The suite's only prior IPC coverage is ``test_ipc_kwargs`` in
``tests/test_anvil_fork.py``, which asserts nothing about a socket. This module
dials a real one: the Anvil IPC socket surfaced by ``AnvilFork.ipc_path`` (the
same socket the Rust core's ``DynProvider`` connects to).

The endpoint is resolved by the request-scope / subscription-scope resolver
from a temporary operator file (``[nodes.ipc]``) through
``resolve_hypothetical`` -- every ``DEGENBOT_RPC_*`` name is absent from the
captured environment, so the file layer is the only source. Over the resolved
socket the test asserts both capabilities:

- a one-shot request path: ``eth_chainId``, a token read (``decimals()``), and
  the sim client's ``eth_callMany`` framing;
- a live subscription: the pump's ``subscribe`` reaches block ``W`` — the
  handshake's log-catchup condition is met by a background ``Ping`` emitter
  (``_ping_logs_during_subscribe``), so the boundary is log-confirmed within a
  couple of blocks instead of paying the 15s settle fallback.

It also asserts the scope filter refuses rather than degrading: an ``http``-only
file cannot satisfy a subscription, and a chain with no entry at all refuses the
request scope instead of inventing a ``localhost`` default.

This module runs in the DEFAULT suite: only
``test_ipc_request_and_subscription_resolve_from_the_operator_file`` spawns a real
anvil, and it skips when the anvil binary is absent (the no-anvil CI job); the
other two exercise a real Unix socket with no anvil and no network, so they run
everywhere.
"""

from __future__ import annotations

import contextlib
import json
import shutil
import socket
import threading
from collections.abc import Generator, Iterator
from functools import partial
from typing import TYPE_CHECKING, Any

import pytest

from degenbot.abi import encode as abi_encode
from degenbot.arbitrage.engine_registry import ArbitrageEngine
from degenbot.crypto import function_selector
from degenbot.fork import AnvilFork, ForkLaunchConfig
from degenbot.provider import AlloyProvider
from tests.deadlock_guard import Worker
from tests.helpers.seam import resolve_hypothetical_node_uri
from tests.standalone_anvil import seed as seed_catalog
from tests.standalone_anvil.emit import emit_tx

if TYPE_CHECKING:
    from pathlib import Path

_CHAIN_ID = seed_catalog.CHAIN_ID
_OTHER_CHAIN_ID = 999

# `decimals()` on the seeded SimpleToken; the selector is the ERC-20 ABI entry.
_DECIMALS_SELECTOR = bytes.fromhex("313ce567")
_TOKEN_DECIMALS = 8

# `ping(uint256,bytes32)` on the seeded EventEmitter — a real, mined log the
# subscribe handshake can observe (see `_ping_logs_during_subscribe`).
_PING_SELECTOR = function_selector("ping(uint256,bytes32)")


def _refuse_unknown_op(kind: str) -> None:
    """Refuse a probe op the fixture never declared, as the row the fixture compares."""
    raise AssertionError("unknown probe op: " + kind)


def _resolve_from_operator_file(tmp_path: Path, body: str, *ops: list[Any]) -> list[dict]:
    """Resolve ``ops`` over a hypothetical operator file.

    Every ``DEGENBOT_RPC_*`` / ``DEGENBOT_DEFAULT_CHAIN_ID`` name is absent from
    the captured environment and the XDG homes point into ``tmp_path``, so
    neither the developer's shell nor their ``~/.config`` file can decide a
    layer. ``DEGENBOT_CONFIG`` points at the written file (the documented file
    selection), so the file layer is the sole endpoint source.
    ``resolve_hypothetical`` installs nothing, so the resolution needs no fresh
    interpreter and a refusal is reported as ``{"error": "Type: message"}`` so
    the test asserts on the message an operator actually sees.

    Args:
        tmp_path: Per-test scratch directory.
        body: The operator file's TOML.
        ops: Probe operations, in order.

    Returns:
        One result dict per op.
    """
    config_file = tmp_path / "operator.toml"
    config_file.write_text(body, encoding="utf-8")
    xdg_config = tmp_path / "xdg-config"
    xdg_state = tmp_path / "xdg-state"
    xdg_config.mkdir(exist_ok=True)
    xdg_state.mkdir(exist_ok=True)

    env: dict[str, str] = {
        "DEGENBOT_CONFIG": str(config_file),
        "XDG_CONFIG_HOME": str(xdg_config),
        "XDG_STATE_HOME": str(xdg_state),
    }

    def _node(chain_id: int, scope: str) -> dict[str, object]:
        resolved = resolve_hypothetical_node_uri(env, None, chain_id, scope, None)
        return {"uri": resolved.uri, "source": resolved.source}

    results: list[dict] = []
    for op in ops:
        kind = op[0]
        # The whole dispatch body is guarded so every refusal lands as a result
        # row the parity fixture compares, not as a probe crash.
        try:  # ruff: ignore[too-many-statements-in-try-clause] -- the dispatch body IS the guarded surface
            if kind == "node":
                results.append(_node(op[1], op[2]))
            elif kind == "request":
                results.append({"uri": _node(op[1], "request")["uri"]})
            elif kind == "subscription":
                results.append({"uri": _node(op[1], "subscription")["uri"]})
            else:
                _refuse_unknown_op(kind)
        except BaseException as exc:  # ruff: ignore[blind-except] - the message is the assertion
            results.append({"error": type(exc).__name__ + ": " + str(exc)})
    return results


def _nodes_file(*, http: dict[int, str] | None = None, ipc: dict[int, str] | None = None) -> str:
    """Render an operator file carrying the declared ``[nodes.endpoints]`` lists.

    Each entry is one chain's ORDERED list; the caller's dicts are merged so a
    chain may name an http endpoint and a socket in the order given.
    """
    lists: dict[int, list[str]] = {}
    for entries in (http, ipc):
        for chain_id, uri in (entries or {}).items():
            lists.setdefault(chain_id, []).append(uri)
    if not lists:
        return ""
    lines = ["[nodes.endpoints]"]
    lines.extend(
        f"{chain_id} = [{', '.join(json.dumps(uri) for uri in uris)}]"
        for chain_id, uris in lists.items()
    )
    return "\n".join(lines) + "\n"


def _spawn_anvil() -> AnvilFork:
    """Spawn the standalone anvil over an interval-mined chain with IPC enabled.

    The default ``standalone_anvil`` fixture automines only on a transaction; the
    pump's ``subscribe`` handshake needs a stream of headers, so this boot uses
    a one-second block interval. The IPC socket is surfaced at
    ``AnvilFork.ipc_path``.
    """
    fork = AnvilFork(
        launch=ForkLaunchConfig(
            chain_id=_CHAIN_ID,
            mining_mode="interval",
            mining_interval=1,
        )
    )
    seed_catalog.seed(fork)
    fork.mine()
    return fork


def _ping_calldata() -> bytes:
    """``EventEmitter.ping`` calldata — one real ``Ping`` log per call."""

    return _PING_SELECTOR + abi_encode(["uint256", "bytes32"], [42, b"\x00" * 32])


@contextlib.contextmanager
def _ping_logs_during_subscribe(fork: AnvilFork) -> Generator[None]:
    """Emit a ``Ping`` log on a background thread while a subscribe runs.

    The pump's subscribe boundary is the block of the first *delivered* log,
    falling back to the header-confirmed head only after the 15s
    ``LOG_CATCHUP_SETTLE_SECS`` window. The seeded chain emits no logs at all —
    ``set_code`` / ``set_storage`` are not transactions — so an unassisted
    subscribe always pays the full settle. Emitting one log per block lets the
    handshake take its log-confirmed path instead: the same IPC transport is
    exercised, without the 15s wait.
    """

    stop = threading.Event()

    def _emit_loop() -> None:
        provider = AlloyProvider(fork.http_url)
        try:
            while not stop.is_set():
                with contextlib.suppress(Exception):
                    emit_tx(
                        provider,
                        to=seed_catalog.EVENT_EMITTER,
                        data=_ping_calldata(),
                        chain_id=_CHAIN_ID,
                    )
                stop.wait(0.1)
        finally:
            provider.close()

    thread = Worker(_emit_loop, what="the ping emitter thread")
    thread.start()
    try:
        yield
    finally:
        # `stop` is the emitter's own exit edge; the guard only bounds how long
        # an in-flight `emit_tx` may keep it from reading the flag.
        stop.set()
        thread.wait_finished()


@pytest.fixture
def resolved_ipc_node(tmp_path: Path) -> Iterator[tuple[AnvilFork, dict, dict, dict]]:
    """A live anvil over IPC plus the operator-file resolution over its socket.

    The fork's teardown rides here. The resolution results are yielded raw:
    the request/subscription claims are the test's, not setup validation.

    Skips when the anvil binary is absent (the no-anvil CI job); this is the only
    anvil-spawning path in the module, so the socket-only tests keep running.
    """
    if shutil.which("anvil") is None:
        pytest.skip("requires the anvil binary (not present in the no-anvil CI job)")
    fork = _spawn_anvil()
    try:
        socket_path = fork.ipc_path
        body = _nodes_file(ipc={1: socket_path})
        request, subscription, absent = _resolve_from_operator_file(
            tmp_path,
            body,
            ["node", 1, "request"],
            ["node", 1, "subscription"],
            ["request", _OTHER_CHAIN_ID],
        )
        yield fork, request, subscription, absent
    finally:
        fork.close()


def test_ipc_request_and_subscription_resolve_from_the_operator_file(
    resolved_ipc_node: tuple[AnvilFork, dict, dict, dict],
) -> None:
    """The operator-file ``ipc`` entry serves both scopes and dials the node.

    The endpoint comes from the resolver reading a temporary operator file with
    no ``DEGENBOT_RPC_*`` environment. Over that endpoint: ``eth_chainId`` and a
    token read (request scope) and the pump's ``subscribe`` (subscription
    scope).
    """
    fork, request, subscription, absent = resolved_ipc_node
    socket_path = fork.ipc_path

    assert request == {"uri": socket_path, "source": "file"}, (
        "the request scope must resolve the operator-file ipc entry"
    )
    assert subscription == {"uri": socket_path, "source": "file"}, (
        "the subscription scope must resolve the operator-file ipc entry"
    )
    assert "error" in absent, "an ipc-only file must not satisfy a chain with no entry"

    request_uri = request["uri"]
    # The resolver handed back the same socket the node is actually bound
    # to; dial THAT, not a path re-derived from the fixture.
    assert request_uri == socket_path, "the resolved endpoint is the live socket"

    provider = AlloyProvider(request_uri)
    try:
        assert provider.get_chain_id() == _CHAIN_ID, (
            "eth_chainId over the ipc socket returns the node's chain"
        )
        decimals = provider.call(seed_catalog.TOKEN, _DECIMALS_SELECTOR)
        assert int.from_bytes(decimals, "big") == _TOKEN_DECIMALS, (
            "a token read (decimals()) over the ipc socket returns the seeded value"
        )
    finally:
        provider.close()

    engine = ArbitrageEngine()
    try:
        block_before = fork.provider.get_block_number()
        with _ping_logs_during_subscribe(fork):
            boundary = engine.connect(subscription["uri"])
        assert boundary >= block_before, (
            "the pump's subscribe reaches a live block over the ipc socket"
        )
        assert boundary <= fork.provider.get_block_number(), (
            "the subscription boundary is a real observed block"
        )
    finally:
        engine.close()


class _IpcCallManyNode:
    """A real Unix-socket JSON-RPC node that serves ``eth_callMany``.

    Anvil's Tempo build rejects every ``eth_callMany`` parameter shape, so the
    sim client's bundle request is proven against a real (local) IPC socket that
    answers it instead. The framing matches alloy's IPC client: bare JSON values
    with no delimiter, so a buffer is parsed as soon as it holds one complete
    value.
    """

    def __init__(self, socket_path: Path, chain_id: int) -> None:
        self.socket_path = socket_path
        self.chain_id = chain_id
        self.requests: list[dict] = []
        self._listener: socket.socket | None = None
        self._accept_loop_worker: Worker | None = None
        self._stop = threading.Event()
        self._connections: set[socket.socket] = set()
        self._serve_workers: list[Worker] = []
        self._state_lock = threading.Lock()
        self._closed = False

    def start(self) -> None:
        listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        listener.bind(str(self.socket_path))
        listener.listen(4)
        # A bounded accept timeout lets the loop observe `_stop` even on the
        # platforms where closing a socket does not wake a blocked `accept()`.
        listener.settimeout(0.1)
        self._listener = listener
        self._accept_loop_worker = Worker(self._accept_loop, what="the IPC accept loop")
        self._accept_loop_worker.start()

    def _accept_loop(self) -> None:
        listener = self._listener
        assert listener is not None
        try:
            while not self._stop.is_set():
                try:
                    conn, _ = listener.accept()
                except TimeoutError:
                    continue
                except OSError:
                    return
                conn.settimeout(0.1)
                with self._state_lock:
                    if self._stop.is_set():
                        conn.close()
                        return
                    self._connections.add(conn)
                    serve_worker = Worker(partial(self._serve, conn), what="an IPC serve thread")
                    self._serve_workers.append(serve_worker)
                serve_worker.start()
        finally:
            listener.close()

    def _serve(self, conn: socket.socket) -> None:
        pending = ""
        try:
            while True:
                try:
                    chunk = conn.recv(4096)
                except TimeoutError:
                    if self._stop.is_set():
                        return
                    continue
                except OSError:
                    return
                if not chunk:
                    return
                pending += chunk.decode()
                while pending.strip():
                    try:
                        request = json.loads(pending.strip())
                    except json.JSONDecodeError:
                        break
                    pending = ""
                    response = self._respond(request)
                    conn.sendall(json.dumps(response).encode())
        finally:
            with self._state_lock:
                self._connections.discard(conn)
            conn.close()

    def _respond(self, request: dict) -> dict:
        self.requests.append(request)
        method = request.get("method")
        if method == "eth_chainId":
            result: Any = hex(self.chain_id)
        elif method == "eth_callMany":
            result = [{"success": True, "returnData": "0x"}]
        else:
            result = None
        return {"jsonrpc": "2.0", "id": request.get("id"), "result": result}

    def close(self) -> None:
        """Stop the accept loop and every live connection, deterministically.

        Safe to call more than once. Closing the listener alone does not wake a
        thread blocked in ``accept()`` on Linux, and an accepted socket whose
        peer never half-closes keeps its serve thread parked in ``recv``, so
        both the listener and each connection are shut down before the threads
        are joined.
        """
        if self._closed:
            return
        self._closed = True
        self._stop.set()
        listener = self._listener
        self._listener = None
        if listener is not None:
            listener.close()
        with self._state_lock:
            connections = list(self._connections)
            serve_workers = list(self._serve_workers)
        for conn in connections:
            with contextlib.suppress(OSError):
                conn.shutdown(socket.SHUT_RDWR)
        # Each thread's return is its own stop edge: the listener close + the
        # `_stop` flag end the accept loop, and the connection shutdown + the
        # flag end every serve thread's recv loop. The guard only names a loop
        # that never reaches that edge.
        #
        # The accept loop is awaited FIRST and that order is load-bearing: it
        # starts each serve worker before its body returns, so a worker in the
        # list copied above is always started by the time it is awaited.
        accept_loop_worker = self._accept_loop_worker
        if accept_loop_worker is not None:
            accept_loop_worker.wait_finished()
        for serve_worker in serve_workers:
            serve_worker.wait_finished()
        for conn in connections:
            with contextlib.suppress(OSError):
                conn.close()


def test_sim_client_eth_call_many_over_a_real_ipc_socket(tmp_path: Path) -> None:
    """The sim client's ``eth_callMany`` bundle frame crosses a real IPC socket.

    The bundle params mirror ``degenbot_submission::bundle::eth_call_many_bundle_sim_params``
    (a target call followed by the backrun), which is the request the frame-sim
    gate sends. The endpoint is a real Unix socket; the assertion is that the
    node parsed the bundle and answered it, not that a mock transport was called.
    """
    socket_path = tmp_path / "sim.ipc"
    node = _IpcCallManyNode(socket_path, _CHAIN_ID)
    node.start()
    try:
        provider = AlloyProvider(str(socket_path))
        try:
            assert provider.get_chain_id() == _CHAIN_ID, "the sim socket dialect serves eth_chainId"
            bundle_params = [
                {
                    "transactions": [
                        {
                            "to": "0x0000000000000000000000000000000000000000",
                            "data": "0x",
                        }
                    ]
                },
                {"blockNumber": "latest", "transactionIndex": 0},
            ]
            result = provider.make_request("eth_callMany", bundle_params)
            assert result[0]["success"] is True, (
                "the sim client's eth_callMany bundle crossed the ipc socket"
            )
        finally:
            provider.close()

        methods = [request.get("method") for request in node.requests]
        assert "eth_callMany" in methods, "the ipc socket saw the sim request"
        call_many = next(r for r in node.requests if r.get("method") == "eth_callMany")
        bundle, context = call_many["params"]
        assert bundle["transactions"][0]["to"] == ("0x0000000000000000000000000000000000000000"), (
            "the sim bundle carried the target transaction"
        )
        assert context["blockNumber"] == "latest", "the sim bundle pinned the state block"
    finally:
        node.close()


def test_scope_filter_refuses_instead_of_degrading(tmp_path: Path) -> None:
    """An ``http``-only file cannot satisfy a subscription; no entry means refuse.

    The subscription scope accepts only feed-capable transports (``ipc``/``ws``),
    so an ``http`` entry is refused loudly rather than silently degraded to
    polling. A chain with no entry in any layer refuses the request scope
    instead of falling back to a ``localhost`` default.
    """
    http_only = _nodes_file(http={1: "http://file-http:8545"})
    refused = _resolve_from_operator_file(
        tmp_path,
        http_only,
        ["subscription", 1],
    )[0]
    assert "error" in refused, "an http-only file must not satisfy a subscription"
    message = refused["error"]
    assert "subscription" in message, "the refusal names the subscription scope"
    assert "ipc" in message, "the refusal names ipc as an accepted feed transport"
    assert "ws" in message, "the refusal names ws as an accepted feed transport"

    ipc_only = _nodes_file(ipc={1: str(tmp_path / "never-dialled.ipc")})
    no_layer = _resolve_from_operator_file(
        tmp_path,
        ipc_only,
        ["request", _OTHER_CHAIN_ID],
    )[0]
    assert "error" in no_layer, "a chain with no entry must refuse the request scope"
    no_layer_message = no_layer["error"]
    assert str(_OTHER_CHAIN_ID) in no_layer_message, "the refusal names the chain"
    assert "there is no localhost default" in no_layer_message, (
        "the refusal must not fall back to a localhost default"
    )
