"""Operator command channel: JSON-lines over a Unix domain socket.

Lets an operator steer a live bot without touching its process. The host bot
runs an :class:`OperatorServer` (an asyncio task) bound to a Unix domain
socket; the ``degenbot path add`` / ``degenbot path discover`` CLI (or any
client) writes ONE JSON command line and reads ONE JSON response line. The wire
format is minimal and versioned so a client built earlier still talks to a
running host built later.

Wire protocol (one JSON object per line, newline-terminated). Each request
carries ``op`` and a ``payload`` object::

    {
        "op": "add_path",
        "payload": {
            "steps": [
                {
                    "family": "V2|V3|V4",
                    "address": "0x..",
                    "hash": "0x..(32-byte v4 pool_id, v4 only)",
                },
                ...,
            ],
            "directions": [true, false],  # optional; auto-resolved if absent
        },
    }
    {"op": "discover", "payload": {"bound": 5}}  # bounded on-demand discovery

    {
        "op": "probe_path",
        "payload": {
            "path_id": 42,
            "optimal_input": 1000000000000000,
            "capital": "self_fund",  # "production" | "self_fund" | "zero_balance"
        },
    }  # optional capital/optimal_input; capital defaults to self_fund
    {
        "op": "set_fleet_posture",
        "payload": {
            "cordon_enter_events": 2,  # ANY subset of the six cordon_* keys
            "cordon_enter_window_ms": 1000,  # (the typed DEGENBOT_FLEET_CORDON_*
            "cordon_duty_percent": 2.0,  # keys); at least one is required;
            "cordon_duty_window_ms": 5000,  # absent keys keep the live value;
            "cordon_exit_clean_ms": 10000,  # cordon_sim_intake_floor also takes
            "cordon_sim_intake_floor": 2,  # null = restore half the slot cap
        },
    }
    {"op": "get_fleet_posture", "payload": {}}  # read thresholds + posture

Response lines::

    {"ok": true, "detail": "..."}
    {"ok": true, "detail": "", "effective": {...}}  # fleet posture ops:
    #   the six cordon_* values + "posture"
    {"ok": false, "error": "..."}

The server maps a ``family`` string to the typed Rust-backed pool family the
registration pipeline consumes, so no Python class object crosses the wire. The
handler (supplied by the host) turns an ``(op, payload)`` pair
into a response dict; the server guards the wire (JSON decode, op dispatch,
exception -> ``{"ok": false}``) so a malformed or failing command never crashes
the host.

The fleet-posture ops (`set_fleet_posture` / `get_fleet_posture`)
re-tune the LIVE cordon thresholds of the process posture
owner through the `degenbot.fleet` mirror home; :func:`handle_fleet_posture_op`
is the host-side helper both the runner's handler and the tests route them
through. Validation of the six values lives ONCE in the Rust core
(`PosturePolicyPatch::validate`) and is surfaced as the typed
`degenbot.fleet.PostureRetuneError`; this layer adds the wire-hygiene
checks (unknown key, empty patch) in front of it — defense-in-depth, not a
second validator. Boot config stays the default source: the op re-tunes the
live policy only.

The protocol is a plain request/response: the host processes each command
concurrently with the pump and replies once the registration pipeline has
accepted it (add-path replies after the per-path registration body completes;
discover replies after the bounded sweep is consumed).
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import Awaitable, Callable
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast

from degenbot import fleet
from degenbot.logging import logger
from degenbot.pathfinding import POOL_KIND_BY_LABEL, POOL_KIND_LABELS, PathStep, PoolKind
from degenbot.runner._sim_submit import ProbeCapital
from degenbot.utils.tasks import cancel_and_reap

if TYPE_CHECKING:
    from degenbot.dispatch import (
        BatchOutcome,
        ProbeReport,
        SimReceipt,
        SimulateVerdict,
        ZeroCapitalDeficit,
    )
    from degenbot.types.chain import ChecksummedAddress

#: Map the PUBLIC wire labels (`V2`/`V3`/`V4`) to the typed pool families used
#: by pathfinding, minted from the core's exported label list
#: (degenbot.pathfinding) — never re-declared here. The wire's spelling is a
#: versioned operator protocol, so it is the upper-case label, NOT the core's
#: internal kebab family tag.
_FAMILY_TO_POOL_KIND = POOL_KIND_BY_LABEL

#: Handler signature: ``async def (op: str, payload: dict) -> dict`` returning a
#: response with ``detail`` (ok) or ``error`` (failure).
OperatorHandler = Callable[[str, dict[str, Any]], Awaitable[dict[str, Any]]]


def capital_from_wire(payload: dict[str, Any]) -> ProbeCapital:
    """Translate a probe payload's ``capital`` spelling into the typed posture.

    Args:
        payload: ``{"path_id": 42, "optimal_input": 1_000_000_000_000_000,
            "capital": "production|self_fund|zero_balance"}``. Both
            ``optimal_input`` and ``capital`` are optional; an absent
            ``capital`` means the self-funded probe the wire has always
            requested.

    Returns:
        The typed capital posture the executor construction consumes.

    Raises:
        ValueError: if the spelling is not one of the accepted modes, or if the
            payload still carries a retired ``self_fund`` / ``zero_balance``
            boolean instead of a ``capital`` mode. Both are refused rather than
            guessed at: silently ignoring the old key would run a probe in a
            posture the caller did not ask for.

    """
    retired = [key for key in ("self_fund", "zero_balance") if key in payload]
    if "capital" not in payload and retired:
        expected = "|".join(mode.value for mode in ProbeCapital)
        msg = (
            f"the retired probe key(s) {', '.join(retired)} are gone: send "
            f'"capital": "{expected}" instead'
        )
        raise ValueError(msg)
    value = payload.get("capital", ProbeCapital.SELF_FUND.value)
    try:
        return ProbeCapital(value)
    except ValueError:
        expected = "|".join(mode.value for mode in ProbeCapital)
        msg = f"unknown capital {value!r} (expected {expected})"
        raise ValueError(msg) from None


def step_from_wire(step: dict[str, Any]) -> PathStep:
    """Translate a wire ``steps`` entry into the pathfinding :class:`PathStep`.

    Args:
        step: ``{"family": "V2|V3|V4", "address": "0x..", "hash": "0x.."?}``.

    Returns:
        A :class:`PathStep` mapping ``family`` to its typed pool kind.

    Raises:
        ValueError: if family is not V2/V3/V4 or address is absent.
        TypeError: if address or hash is not a string, the V4 hash is missing,
            or a non-V4 step carries a hash.

    """
    family = step.get("family")
    pool_kind = _FAMILY_TO_POOL_KIND.get(family)  # type: ignore[arg-type]
    if pool_kind is None:
        # The expected set is the core's minted wire-label list, so the
        # refusal names the vocabulary the operator channel actually accepts.
        expected = "|".join(POOL_KIND_LABELS)
        msg = f"unknown pool family {family!r} (expected {expected})"
        raise ValueError(msg)
    address = step.get("address")
    if not address:
        msg = f"{family} step is missing an address"
        raise ValueError(msg)
    if not isinstance(address, str):
        msg = f"{family} step address must be a string"
        raise TypeError(msg)
    step_hash = step.get("hash")
    if step_hash is not None and not isinstance(step_hash, str):
        msg = f"{family} step hash must be a string"
        raise TypeError(msg)
    if pool_kind is PoolKind.V4 and step_hash is None:
        msg = f"{family} step is missing a hash"
        raise ValueError(msg)
    if pool_kind is not PoolKind.V4 and step_hash is not None:
        msg = f"{family} step carries a hash but is not V4"
        raise TypeError(msg)
    return PathStep(
        type=pool_kind,
        address=cast("ChecksummedAddress", address),
        hash=step_hash,
    )


#: The six fleet-posture threshold key names `set_fleet_posture` accepts
#: (the degenbot-config typed keys, env `DEGENBOT_FLEET_CORDON_*`). Anything
#: else is refused at the wire before it reaches the Rust validator —
#: defense-in-depth over layer 2, not a second validator.
FLEET_POSTURE_THRESHOLD_KEYS = frozenset({
    "cordon_enter_events",
    "cordon_enter_window_ms",
    "cordon_duty_percent",
    "cordon_duty_window_ms",
    "cordon_exit_clean_ms",
    "cordon_sim_intake_floor",
})


def handle_fleet_posture_op(op: str, payload: dict[str, Any]) -> dict[str, Any]:
    """Handle the two fleet-posture ops through the `degenbot.fleet` mirror.

    The host-side helper the runner's operator handler routes
    `set_fleet_posture` / `get_fleet_posture` through (and the round-trip
    tests exercise over a real socket). Sync by design — the channel body
    is two cheap FFI round-trips; the host's async handler calls it
    directly from its async body. The mirror home is imported lazily: the
    transport module stays independent of the compiled extension, and the
    home mints on the first op that actually runs (the ADR-013 barrier).

    Args:
        op: The command op (`set_fleet_posture` or `get_fleet_posture`).
        payload: The command payload — a partial patch over
            :data:`FLEET_POSTURE_THRESHOLD_KEYS` for the set op (at least
            one key; `cordon_sim_intake_floor` also takes `None` =
            restore half the slot cap); ignored for the get op.

    Returns:
        A handler-shaped response: ``{"effective": {...}}`` on success (the
        effective policy echoed — all six fields + the current posture), or
        ``{"error": "..."}`` on an unknown op/key, an empty patch, or a
        refused patch (the typed ``PostureRetuneError`` surfaces verbatim).

    """
    if op == "get_fleet_posture":
        return {"effective": fleet.current_posture()}
    if op == "set_fleet_posture":
        unknown = sorted(set(payload) - FLEET_POSTURE_THRESHOLD_KEYS)
        if unknown:
            return {"error": f"unknown fleet-posture threshold key(s): {', '.join(unknown)}"}
        if not payload:
            return {"error": "set_fleet_posture needs at least one threshold key (empty patch)"}
        try:
            effective = fleet.set_posture_thresholds(payload)
        except fleet.PostureRetuneError as exc:
            return {"error": f"{type(exc).__name__}: {exc}"}
        return {"effective": effective}
    return {"error": f"unknown op {op!r}"}


#: The response keys :func:`wrap_handler` copies onto the wire verbatim beside
#: ``detail``: the fleet-posture echo, the add-path identity, and the WHOLE
#: execution-probe evidence row. A projection that grows a key must add it here,
#: because the wrapper forwards nothing it does not name — a dropped key is
#: evidence a client cannot audit (``tests/operator/test_operator_channel.py``
#: pins the projection against this list).
PASSTHROUGH_RESPONSE_KEYS = (
    "effective",
    "sequence",
    "path_id",
    "permutation",
    "capital",
    "current_block",
    "assembly",
    "outcome",
    "receipt",
    "bucket",
    "revert",
    "zero_capital",
    "planning",
    "submission",
)


def wrap_handler(
    handler: OperatorHandler,
) -> OperatorHandler:
    """Wrap a host ``(op, payload) -> response`` handler with wire hygiene.

    Turns any raised exception into a ``{"ok": false, "error": ...}`` response
    (never crashes the host), and provides a convenient success/error spelling:
    the handler returns ``{"detail": ...}`` on success or ``{"error": ...}`` on
    failure, and the wrapper normalizes both to the wire shape.

    Args:
        handler: The raw host ``(op, payload) -> response`` coroutine.

    Returns:
        The wrapped handler the :class:`OperatorServer` dispatches to.

    """

    async def wrapped(op: str, payload: dict[str, Any]) -> dict[str, Any]:
        try:
            resp = await handler(op, payload)
        except Exception as exc:  # ruff: ignore[blind-except] - wire boundary: never crash host
            logger.error(f"[operator] {op} failed: {exc}")
            return {"ok": False, "error": f"{type(exc).__name__}: {exc}"}
        if resp.get("error"):
            return {"ok": False, "error": resp["error"]}
        ok: dict[str, Any] = {"ok": True, "detail": resp.get("detail", "")}
        # The typed projections ride beside `detail` (handlers that return none
        # of these keys are unchanged — the wire gains no empty key).
        for key in PASSTHROUGH_RESPONSE_KEYS:
            if key in resp:
                ok[key] = resp[key]
        return ok

    return wrapped


def _decode_request(line: bytes) -> tuple[str, dict[str, Any]]:
    """Decode one request line into an ``(op, payload)`` pair.

    Args:
        line: The raw request line from the wire.

    Returns:
        A tuple of the command ``op`` and its ``payload`` dict.

    Raises:
        ValueError: if the line is not a JSON object with an ``op`` key.
        TypeError: if the ``payload`` is present but not a dict.

    """
    try:
        req = json.loads(line.decode("utf-8"))
    except (json.JSONDecodeError, UnicodeDecodeError, TypeError) as exc:
        msg = f"invalid request JSON: {exc}"
        raise ValueError(msg) from None
    op = req.get("op")
    if op is None:
        msg = "request is missing 'op'"
        raise ValueError(msg)
    payload = req.get("payload", {})
    if not isinstance(payload, dict):
        msg = "'payload' must be a dict"
        raise TypeError(msg)
    return op, payload


#: The structural non-submission evidence every execution-probe response carries.
#:
#: A probe runs on the core's dedicated ``ProbeExecutor``, whose construction
#: takes only sim-side handles: no signer, no nonce lane, no relay fan-out, and
#: no broadcast target. There is no submit stage to reach, so the claim is a fact
#: about the executor's shape — ``possible: false`` — not an observation that
#: something was screened. ``observed`` stays ``false`` for the same reason: a
#: probe cannot produce a submission record, so a report claiming one is a
#: short-circuited surface and its consumer must fail closed.
PROBE_SUBMISSION_EVIDENCE: dict[str, Any] = {
    "possible": False,
    "observed": False,
    "evidence": "dedicated ProbeExecutor has no submit lane",
}


def execution_probe_response(
    path_id: int,
    report: ProbeReport,
    *,
    current_block: int,
) -> dict[str, Any]:
    """Project one typed probe report into the operator's dry-run probe response.

    The report is the probe executor's own: ``records`` carry the assembly and
    simulate verdicts, ``encoded`` carries the production encoder's planning
    rows, and ``capital`` names the funding posture the call ran under. There is
    no submit-record list to screen: a probe has no submit lane, so the
    non-submission claim is structural — the ``submission`` object states it and
    the ``submit`` slot must stay empty, which is the one assertion left to make.

    The response states evidence rather than summarizing it: it carries the
    simulate verdict's own label (`profitable` and `gas-unprofitable` are
    distinguishable, because a receipt below the profit floor is not a successful
    arbitrage), the raw failure bucket AND the raw revert bytes, so a consumer
    classifies an outcome from evidence rather than from a normalized label it
    would have to trust.

    Args:
        path_id: The probed path (the wire's own id, echoed back).
        report: The typed `ProbeReport` the probe executor returned.
        current_block: The block the probed ``ExecutionProbeRequest`` was quoted
            at. The caller's request owns it — the probe report carries no request
            context — so it is stated here explicitly rather than guessed from
            whatever block the session has advanced to.

    Returns:
        The wire response: path id, permutation, capital, the probed block, the
        assembly verdict, the structural ``submission`` evidence, the simulate
        verdict's typed label (or the assembly skip label when no simulation
        ran), the receipt for a receipt-bearing verdict, and — for a failure —
        the raw ``bucket``, the raw ``revert`` hex, the deficit's typed
        ``zero_capital`` object (``asset`` / ``required`` / ``available``) when
        the failure is a capital-policy refusal, and, when the production encoder
        composed a row, the encoded planning summary.

    Raises:
        RuntimeError: If the report does not carry exactly one outcome, or if a
            record somehow carries a submit verdict.

    """
    if len(report.records) != 1:
        msg = f"execution probe expected one outcome, got {len(report.records)}"
        raise RuntimeError(msg)
    record = report.records[0]
    if record.submit is not None:
        msg = "execution probe reported a submit verdict; the probe executor has no submit lane"
        raise RuntimeError(msg)
    response: dict[str, Any] = {
        "path_id": path_id,
        "permutation": record.path_type,
        "capital": report.capital,
        "current_block": int(current_block),
        "assembly": record.assembly_label,
        "submission": dict(PROBE_SUBMISSION_EVIDENCE),
    }
    verdict = record.simulate
    if verdict is None:
        response["outcome"] = record.assembly_label
        return response
    # The typed verdict label itself: a consumer must be able to tell a
    # profitable simulation from a receipt that only cleared its gas floor, and
    # neither may be inferred from an "ok" spelling.
    kind = verdict.kind()
    response["outcome"] = kind
    receipt = _receipt_field(getattr(verdict, "receipt", None))
    if receipt is not None:
        response["receipt"] = receipt
    if kind == "failed":
        # `kind` is the verdict's own typed label, so this arm is the one place a
        # failure detail exists; the cast states that narrowing for the checker
        # and changes nothing at runtime (a non-failed verdict never gets here).
        failed = cast("SimulateVerdict.Failed", verdict)
        response["bucket"] = failed.detail.bucket
        response["revert"] = _revert_hex(failed.detail)
        # A refusal's DATA half: the typed deficit a capital-policy refusal
        # carries. `bucket == "insolvent-zero-capital"` says which answer this
        # is; these three fields say what the stream could not fund, so no client
        # parses the rendered message. Ordinary failures (`encode-failed`, a
        # revert, `no-profit`) have no deficit and project no key at all, which
        # is what keeps the two refused-stream kinds distinct on the wire.
        deficit = _zero_capital_field(getattr(failed.detail, "zero_capital", None))
        if deficit is not None:
            response["zero_capital"] = deficit
    planning = _encoded_plan(report, record)
    if planning is not None:
        response["planning"] = planning
    return response


def _receipt_field(receipt: SimReceipt | None) -> dict[str, int] | None:
    """Project one receipt-bearing verdict's own receipt onto the wire.

    Args:
        receipt: The verdict's ``SimReceipt`` (a profitable or gas-unprofitable
            simulation), or ``None`` for any other verdict.

    Returns:
        ``{"gross_profit", "net_profit", "gas_used"}`` — the numbers the
        simulation itself reported, so an executed row states what it earned
        instead of an adjective — or ``None``.

    """
    if receipt is None:
        return None
    return {
        "gross_profit": int(receipt.gross_profit),
        "net_profit": int(receipt.net_profit),
        "gas_used": int(receipt.gas_used),
    }


def _revert_hex(detail: object) -> str:
    """Read one failure record's raw revert bytes as a ``0x`` hex string.

    The bytes come from the record's ONE serializer shape (``record()``), so the
    wire carries the same bytes the ``[sim-fail]`` renderer prints — a consumer
    can check the selector itself instead of believing the bucket label.

    Args:
        detail: The verdict's ``FailureDetail``.

    Returns:
        The raw revert data as ``0x``-prefixed hex (``"0x"`` when the failure
        carried no return data at all, e.g. an orchestration-only bucket).

    """
    record = getattr(detail, "record", None)
    if not callable(record):
        return "0x"
    rendered = record()
    revert = rendered.get("revert_data") if hasattr(rendered, "get") else None
    return revert if isinstance(revert, str) else "0x"


def _zero_capital_field(deficit: ZeroCapitalDeficit | None) -> dict[str, int | str] | None:
    """Project one typed zero-capital deficit onto its wire object.

    Args:
        deficit: The report's ``FailureDetail.zero_capital`` (a typed
            ``ZeroCapitalDeficit``), or ``None`` when the failure is not a
            capital-policy refusal.

    Returns:
        ``{"asset", "required", "available"}`` — the deficit's own three fields,
        never a re-derived shortfall — or ``None``.

    """
    if deficit is None:
        return None
    return {
        "asset": deficit.asset,
        "required": int(deficit.required),
        "available": int(deficit.available),
    }


def _encoded_plan(report: ProbeReport, record: BatchOutcome) -> dict[str, Any] | None:
    """Summarize the production encoder's row for ``record``'s candidate.

    The planner's evidence is kept to what a fail-closed report needs to tell a
    real encode from a missing one — the target, the native value, and the
    calldata length (the bytes themselves stay on the typed report).

    Returns:
        The planning summary, or ``None`` when this call composed no row for the
        record (an assembly skip or a failed simulation).

    """
    candidate = record.candidate_id
    for encoded in report.encoded:
        row = encoded.candidate_id
        if (row.path_id, row.deployment_id) == (candidate.path_id, candidate.deployment_id):
            return {
                "execution_target": encoded.execution_target,
                "value": int(encoded.value),
                "calldata_len": len(encoded.execute_calldata),
            }
    return None


class OperatorServer:
    """A Unix-domain-socket command server for a live bot.

    Run :meth:`serve` as an asyncio task (e.g. a background task on the
    registration loop). It accepts one or more concurrent client connections,
    reads one JSON request line, routes it to the wrapped handler, and writes
    one JSON response line. The handler is wrapped by :func:`wrap_handler` so a
    failing command replies with ``{"ok": false}`` instead of raising into the
    host.

    Args:
        handler: async ``(op, payload) -> dict`` (see :data:`OperatorHandler`).
        socket_path: filesystem path for the Unix domain socket.
        request_timeout: seconds to wait for a request line before dropping the
            connection (default 60).

    """

    def __init__(
        self,
        handler: OperatorHandler,
        *,
        socket_path: str,
        request_timeout: float = 60.0,
    ) -> None:
        """Bind an :class:`OperatorServer` to ``socket_path`` with ``handler``.

        Args:
            handler: async ``(op, payload) -> dict`` command dispatcher.
            socket_path: filesystem path for the Unix domain socket.
            request_timeout: seconds to wait for a request line (default 60).

        """
        self._handler = wrap_handler(handler)
        self._socket_path = socket_path
        self._request_timeout = request_timeout
        self._server: asyncio.AbstractServer | None = None
        self._serving: asyncio.Task[None] | None = None
        self._ready = asyncio.Event()

    async def serve(self) -> None:
        """Start the socket server and accept connections until closed.

        Runs forever (cancellable); the caller starts it with
        ``asyncio.create_task`` and cancels it on shutdown. The ``serve_forever``
        loop runs as its own future so :meth:`close` can cancel it (without
        that, ``wait_closed`` in ``close`` would block on the still-pending
        loop).
        """
        self._server = await asyncio.start_unix_server(self._on_client, self._socket_path)
        self._ready.set()  # socket is bound + listening: readiness signal
        self._serving = asyncio.ensure_future(self._server.serve_forever())
        async with self._server:
            await self._serving

    async def wait_ready(self, timeout_s: float = 5.0) -> None:
        """Wait until :meth:`serve` has bound the socket and is listening.

        Args:
            timeout_s: seconds to wait before raising :class:`TimeoutError`.

        """
        await asyncio.wait_for(self._ready.wait(), timeout_s)

    async def _handle_line(self, line: bytes) -> dict[str, Any]:
        """Decode + dispatch one request line to the wrapped handler.

        Args:
            line: The raw request line from the wire.

        Returns:
            The wire response dict (``{"ok": bool, ...}``); a decode or
            dispatch error becomes an ``{"ok": false, "error": ...}`` response.

        """
        try:
            op, payload = _decode_request(line)
        except ValueError as exc:
            return {"ok": False, "error": str(exc)}
        return await self._handler(op, payload)

    async def _on_client(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        """Handle a single client connection: one request in, one response out.

        Args:
            reader: The client's stream reader.
            writer: The client's stream writer.

        Raises:
            asyncio.CancelledError: if the server task is cancelled mid-connection
                (propagated so task teardown observes the cancellation).

        """
        peer = writer.get_extra_info("peername")
        try:
            line = await asyncio.wait_for(reader.readline(), timeout=self._request_timeout)
            if not line:
                resp = {"ok": False, "error": "empty request"}
            else:
                resp = await self._handle_line(line)
        except TimeoutError:
            logger.warning(f"[operator] request timeout from {peer}; dropping")
            return
        except asyncio.CancelledError:
            raise
        except Exception as exc:  # ruff: ignore[blind-except] - never leak a connection error
            logger.error(f"[operator] connection error: {exc}")
            return
        try:
            writer.write((json.dumps(resp) + "\n").encode("utf-8"))
            await writer.drain()
        except (ConnectionError, OSError) as exc:
            # The peer may have gone away (e.g. a readiness probe that
            # closes immediately): dropping the response is safe — the
            # protocol is one-request-one-response, so there is nothing
            # left to salvage on this connection.
            logger.warning(f"[operator] dropping response to {peer}: {exc}")
            return
        writer.close()
        await writer.wait_closed()

    async def close(self) -> None:
        """Stop accepting connections and remove the socket file.

        Self-sufficient: cancels the in-flight ``serve_forever`` loop (so
        ``wait_closed()`` cannot block on it) then closes the server and unlinks
        the socket. Safe to call whether ``serve()`` is still running, was
        cancelled by the host, or is running on another thread's event loop.
        """
        if self._serving is not None and not self._serving.done():
            await cancel_and_reap(self._serving)
        if self._server is not None:
            self._server.close()
            await self._server.wait_closed()
        await asyncio.to_thread(Path(self._socket_path).unlink, missing_ok=True)


async def send_command(socket_path: str, op: str, payload: dict[str, Any]) -> dict[str, Any]:
    """Connect to a running :class:`OperatorServer` and send one command.

    Args:
        socket_path: the Unix domain socket path the server listens on.
        op: command op (``add_path`` / ``discover`` / ``probe_path`` /
            ``set_fleet_posture`` / ``get_fleet_posture``).
        payload: the command payload.

    Returns:
        The server's response dict (``{"ok": bool, "detail"/"error": ...}``).

    Raises:
        RuntimeError: if the server sends no response line.

    """
    reader, writer = await asyncio.open_unix_connection(socket_path)
    try:
        req = json.dumps({"op": op, "payload": payload})
        writer.write((req + "\n").encode("utf-8"))
        await writer.drain()
        line = await reader.readline()
        if not line:
            msg = f"no response from operator server at {socket_path}"
            raise RuntimeError(msg)
        return json.loads(line.decode("utf-8"))
    finally:
        writer.close()
        await writer.wait_closed()
