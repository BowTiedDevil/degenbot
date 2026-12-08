"""The session's explicit execution probe: typed request in, own report out.

The probe now runs on the core's DEDICATED, correlated probe executor:

* the CONSTRUCTION is the sim half of the session executor's and nothing else —
  no signer, no nonce read, no submit provider, no relay dial, no run-mode
  stance, and no capital posture on the submitting lane (pinned here);
* the CALL is a typed `ExecutionProbeRequest` handed to the executor, whose
  reply is that call's own `ProbeReport` — so concurrent probes need no lock and
  a cancelled probe leaves nothing for the next caller to take.

The REQUEST's amount vector is quoted by the CORE, not here: the operator
adapter forwards the engine, the provider, the path, the fixed input, and the
block to `degenbot.dispatch.quote_execution_probe` (`EngineStages::
quote_exact_input_path` behind it), which prices a V2 hop with the production
pool math and a V3/V4 hop with the canonical on-chain quoter at that block. The
vector-parity proof lives in the Rust crate's pinned-quoter tests
(`arb_engine::probe_quote`); what this file pins is the ADAPTER — one call, the
session's own block, and the typed request handed to the executor unchanged.

The temporary `SubmissionStance.PROBE` + shared-drain `BatchExecutor.probe_path`
path, the session probe lock, and the abandoned-probe reaper are GONE; nothing
here can reinstate them without failing a test.
"""

from __future__ import annotations

import asyncio
from dataclasses import replace
from typing import Any

import pytest

from degenbot.dispatch import ExecutionProbeRequest, quote_execution_probe
from degenbot.runner._dispatch import RelayFanOut
from degenbot.runner._session_phase import SessionPhase
from degenbot.runner._sim_submit import (
    ExecutorInputs,
    ProbeCapital,
    build_batch_executor,
    build_probe_executor,
)
from degenbot.runner.session import Session
from tests.deadlock_guard import DEADLOCK_GUARD_S
from tests.helpers.seam import quote_execution_probe_py
from tests.helpers.session import (
    OFFLINE_RELAY,
    offline_cfg,
    resolved_test_actors,
    session_for_test,
)

#: The block the standard fake dispatcher clocks the session at.
SESSION_BLOCK = 12_345


class _QuoteSeam:
    """The core quote seam's Python stand-in: records the ask, answers one vector.

    The REAL seam derives the vector (production V2 math, canonical on-chain
    V3/V4 quotes) and refuses an unregistered path. This double does the same
    shape of work with fixed numbers so the adapter's contract — one call, the
    session's block, the request handed on unchanged — is what the assertions
    read. A ``gate`` parks the call inside its own await, which is how the
    cancellation tests observe the quoting phase.
    """

    def __init__(
        self,
        *,
        gate: asyncio.Event | None = None,
        provider: Any = None,
    ) -> None:
        self.gate = gate
        self.provider = provider
        self.asks: list[dict[str, Any]] = []
        self.entered = asyncio.Event()

    async def __call__(
        self,
        engine: Any,
        provider: Any,
        *,
        path_id: int,
        optimal_input: int,
        current_block: int,
    ) -> ExecutionProbeRequest:
        self.asks.append({
            "engine": engine,
            "provider": provider,
            "path_id": path_id,
            "optimal_input": optimal_input,
            "current_block": current_block,
        })
        self.entered.set()
        if self.gate is not None:
            await self.gate.wait()
        if path_id == 999:
            msg = f"probe_path: path {path_id} is not registered"
            raise ValueError(msg)
        if path_id == 7:
            # The three-hop shape: a V2 hop at 10x, then the two concentrated
            # hops at their fixed prices.
            consumed = [optimal_input, optimal_input * 10, 20_000]
            outputs = [optimal_input * 10, 20_000, 600_000]
        else:
            consumed = [optimal_input]
            outputs = [1_000_000]
        return ExecutionProbeRequest(
            path_id=path_id,
            optimal_input=optimal_input,
            hop_outputs=outputs,
            consumed_inputs=consumed,
            current_block=current_block,
            base_fee_next=77,
            block_timestamp=1_700_000_001,
        )


class _FakeReport:
    """Stand-in for the FFI `ProbeReport`: the fields a caller reads back."""

    def __init__(self, **fields: Any) -> None:
        self.__dict__.update(fields)

    def __eq__(self, other: object) -> bool:
        return isinstance(other, _FakeReport) and self.__dict__ == other.__dict__

    # Field-equality is the only comparison the fixtures use; the stand-in is
    # never a set member or a dict key, so it is explicitly unhashable.
    __hash__ = None

    def __repr__(self) -> str:
        return f"_FakeReport({self.__dict__})"


class _ProbeExecutor:
    """A fake probe executor: it records each call's typed request and answers it.

    A real executor correlates through the call's OWN channel, so there is no
    queue here either: each call parses its request and answers with a report
    describing it. ``hold`` parks a call inside its own ``probe`` await, which is
    how the concurrency and cancellation tests observe the lifecycle.
    """

    def __init__(self, hold: asyncio.Event | None = None, capital: str = "self_fund") -> None:
        self.hold = hold
        self.capital = capital
        self.requests: list[Any] = []
        self.holds = asyncio.Event()
        self.in_flight = 0
        self.max_in_flight = 0
        self.cancelled = 0
        self.entered = asyncio.Event()

    async def probe(self, request: Any) -> Any:
        assert isinstance(request, ExecutionProbeRequest)
        self.requests.append(request)
        self.in_flight += 1
        self.max_in_flight = max(self.max_in_flight, self.in_flight)
        self.entered.set()
        try:
            if self.hold is not None:
                await self.hold.wait()
            else:
                # A few turns stand in for the real stage's awaits, so an
                # unserialized pair genuinely overlaps.
                for _ in range(10):
                    await asyncio.sleep(0)
        except asyncio.CancelledError:
            self.cancelled += 1
            raise
        finally:
            self.in_flight -= 1
        return _FakeReport(
            capital=self.capital,
            path_id=request.path_id,
            optimal_input=request.optimal_input,
            hop_outputs=request.hop_outputs,
            consumed_inputs=request.consumed_inputs,
        )


async def _guarded(awaitable: Any) -> Any:
    """Await an in-process result under the deadlock budget (a guard, not an assertion)."""
    return await asyncio.wait_for(awaitable, DEADLOCK_GUARD_S)


def _session(**actors: Any) -> Session:
    """The standard started session in the running phase, over this test's seams."""
    session = session_for_test(**actors)
    session.phase = SessionPhase.RUNNING
    return session


def _install(
    session: Session, executor: Any, capital: ProbeCapital = ProbeCapital.SELF_FUND
) -> None:
    """Pre-seed the session's per-posture probe executor cache."""
    session.probe_executors[capital] = executor


class _RelayProvider:
    """The broadcast provider double the fan-out hands back."""

    def as_async_alloy(self) -> str:
        return "relay-provider"


class _RelayDial:
    """The relay fan-out's dial: record each endpoint instead of opening one."""

    def __init__(self) -> None:
        self.urls: list[str] = []

    async def __call__(self, relay_url: str) -> _RelayProvider:
        self.urls.append(relay_url)
        return _RelayProvider()


def _fan_out() -> tuple[_RelayDial, RelayFanOut]:
    """The session's relay fan-out over this test's recording dial."""
    dial = _RelayDial()
    return dial, RelayFanOut(dial=dial)


@pytest.mark.asyncio
async def test_probe_path_quotes_exact_inputs_into_one_typed_request() -> None:
    """The adapter asks the core ONCE, at the session's block, and hands on its vector."""
    executor = _ProbeExecutor()
    seam = _QuoteSeam()
    session = _session(probe_quote=seam)
    _install(session, executor)

    report = await session.probe_path(7, optimal_input=100)

    (ask,) = seam.asks
    assert ask["engine"] is session.actors.engine_registry.engine, (
        "the ask names the session's engine"
    )
    assert ask["provider"] is session.actors.async_w3.as_async_alloy(), (
        "the ask names the session's provider, unwrapped to the Rust handle"
    )
    assert (ask["path_id"], ask["optimal_input"]) == (7, 100)
    assert ask["current_block"] == SESSION_BLOCK, "the ask is pinned to the session's block"

    (request,) = executor.requests
    assert request.path_id == 7
    assert request.optimal_input == 100
    assert request.hop_outputs == [1000, 20_000, 600_000]
    assert request.consumed_inputs == [100, 1000, 20_000]
    assert request.current_block == SESSION_BLOCK
    assert request.base_fee_next == 77
    assert request.block_timestamp == 1_700_000_001
    assert report.path_id == 7, "the caller receives ITS call's report"


@pytest.mark.asyncio
async def test_probe_path_refuses_invalid_inputs_before_any_call() -> None:
    """Input validation is the probe surface's, and it fires before the quote seam."""
    executor = _ProbeExecutor()
    seam = _QuoteSeam()
    session = _session(probe_quote=seam)
    _install(session, executor)

    with pytest.raises(ValueError, match="optimal_input must be positive"):
        await session.probe_path(7, optimal_input=0)
    assert seam.asks == [], "a non-positive input never reaches the quote seam"

    with pytest.raises(ValueError, match="not registered"):
        await session.probe_path(999, optimal_input=100)

    assert executor.requests == [], "no probe was dispatched"


@pytest.mark.asyncio
async def test_a_core_quote_refusal_reaches_the_caller_and_dispatches_no_probe() -> None:
    """A quote the core refuses (a missing pool, a quoter revert) stops the call."""

    class _RefusingSeam(_QuoteSeam):
        async def __call__(self, engine: Any, provider: Any, **ask: Any) -> ExecutionProbeRequest:
            await super().__call__(engine, provider, **ask)
            msg = "probe_path: pool 999 for path 7 is not registered"
            raise RuntimeError(msg)

    executor = _ProbeExecutor()
    session = _session(probe_quote=_RefusingSeam())
    _install(session, executor)

    with pytest.raises(RuntimeError, match="is not registered"):
        await session.probe_path(7, optimal_input=100)

    assert executor.requests == [], "a refused quote dispatches nothing"


# ── Construction: nothing submission-shaped crosses the boundary ──────


class _ConstructionProvider:
    """The session provider the construction boundaries read.

    ``get_transaction_count`` is the nonce seed the SUBMITTING lane reads; a
    probe must never call it, which is what ``nonce_reads`` pins.
    """

    def __init__(self) -> None:
        self.nonce_reads: list[str] = []

    async def get_transaction_count(self, address: str) -> int:
        self.nonce_reads.append(address)
        return 5

    def as_async_alloy(self) -> object:
        return object()


def _inputs(
    *,
    live: bool = True,
    relay_posture: Any = None,
    relay_fan_out: RelayFanOut | None = None,
) -> ExecutorInputs:
    """The construction inputs one boundary is built over.

    ``live=True`` is the LIVE configuration (``cfg.dry_run is False``) that a
    probe has to be safe under. The relay fan-out is the boundary's own unless a
    test hands in the one its dial is attached to.
    """
    cfg = offline_cfg(live=live)
    assert cfg.dry_run is not live
    return ExecutorInputs(
        sim_ctx=object(),
        dispatcher=object(),
        engine=object(),
        provider=_ConstructionProvider(),
        cfg=cfg,
        relay_posture=relay_posture,
        relay_fan_out=relay_fan_out if relay_fan_out is not None else RelayFanOut(),
    )


def _recorder() -> tuple[list[dict[str, Any]], Any]:
    """The construction seam: record the FFI kwargs instead of building Rust."""
    calls: list[dict[str, Any]] = []

    def build(**kwargs: Any) -> str:
        calls.append(kwargs)
        return "executor"

    return calls, build


@pytest.mark.asyncio
async def test_the_probe_construction_is_non_submitting_and_reads_no_nonce() -> None:
    """No signer, nonce read, submit provider, relay dial, or run-mode stance.

    Non-submission here is a MISSING FIELD set, not a flag: the probe boundary
    cannot hand the FFI a key holder, a nonce seed, a submit provider, or a
    broadcast fan-out, so there is no dry-run stance to honor and nothing to
    refuse later.
    """
    dialed, fan_out = _fan_out()
    calls, build = _recorder()
    inputs = replace(
        _inputs(relay_posture=OFFLINE_RELAY, relay_fan_out=fan_out),
        capital=ProbeCapital.ZERO_BALANCE,
    )

    executor = build_probe_executor(inputs, probe_builder=build)

    assert executor == "executor"
    assert dialed.urls == [], "a probe construction dials no relay"
    assert inputs.provider.nonce_reads == [], "a probe construction reads no nonce"
    (kwargs,) = calls
    assert set(kwargs) == {
        "context",
        "dispatcher",
        "engine",
        "provider",
        "capital",
        "deployments",
        "target_selection",
    }, f"only sim-side handles cross: {sorted(kwargs)}"
    for absent in (
        "signer",
        "operator_nonce",
        "submit_provider",
        "dry_run",
        "broadcast_providers",
    ):
        assert absent not in kwargs, f"{absent} must not reach a probe construction"
    assert kwargs["capital"] == "zero_balance", "one value, handed over as its spelling"


@pytest.mark.asyncio
async def test_a_live_production_pipeline_keeps_the_run_mode_and_the_relay_fan_out() -> None:
    """The submitting construction is unchanged: the run mode and the posture decide."""
    dialed, fan_out = _fan_out()
    calls, build = _recorder()

    await build_batch_executor(
        _inputs(relay_posture=OFFLINE_RELAY, relay_fan_out=fan_out),
        engine_builder=build,
    )

    assert dialed.urls == list(OFFLINE_RELAY.relay_urls)
    (kwargs,) = calls
    assert kwargs["dry_run"] is False, "a live production executor still submits"
    assert kwargs["broadcast_providers"] == ["relay-provider"]
    assert "capital" not in kwargs, (
        "the submitting lane names no capital posture: its own balances are the posture"
    )


@pytest.mark.asyncio
async def test_a_dry_run_session_keeps_its_production_relay_fan_out() -> None:
    """A dry-run production session is unchanged: the fan-out is still resolved."""
    dialed, fan_out = _fan_out()
    calls, build = _recorder()

    await build_batch_executor(
        _inputs(live=False, relay_posture=OFFLINE_RELAY, relay_fan_out=fan_out),
        engine_builder=build,
    )

    assert dialed.urls == list(OFFLINE_RELAY.relay_urls)
    (kwargs,) = calls
    assert kwargs["dry_run"] is True
    assert kwargs["broadcast_providers"] == ["relay-provider"]


@pytest.mark.asyncio
async def test_the_session_builds_one_probe_executor_per_capital_posture() -> None:
    """All three modes are representable, each built once, and a repeat reuses it."""
    builds: list[ProbeCapital] = []

    def factory(_owner: Session, capital: ProbeCapital) -> _ProbeExecutor:
        builds.append(capital)
        return _ProbeExecutor()

    session = _session(probe_quote=_QuoteSeam(), probe_executor_factory=factory)

    for capital in (
        ProbeCapital.SELF_FUND,
        ProbeCapital.SELF_FUND,
        ProbeCapital.ZERO_BALANCE,
        ProbeCapital.PRODUCTION,
    ):
        await session.probe_path(7, optimal_input=100, capital=capital)
        assert session.probe_executors[capital] is not None

    assert builds == [
        ProbeCapital.SELF_FUND,
        ProbeCapital.ZERO_BALANCE,
        ProbeCapital.PRODUCTION,
    ], "each mode builds once and a repeat reuses the executor it built"
    assert set(session.probe_executors) == {
        ProbeCapital.SELF_FUND,
        ProbeCapital.ZERO_BALANCE,
        ProbeCapital.PRODUCTION,
    }


# ── Correlation: concurrent, cancelled, and mode-swapped calls ────────


@pytest.mark.asyncio
async def test_concurrent_probes_overlap_and_each_owns_its_report() -> None:
    """No lock: two probes are in flight TOGETHER and each gets its own report.

    The retired serialization existed only because the shared drain could hand a
    caller someone else's row. With a per-call channel there is nothing to take,
    so the session lets the calls overlap — and each caller still receives the
    path and amount it asked for.
    """
    hold = asyncio.Event()
    executor = _ProbeExecutor(hold=hold)
    session = _session(probe_quote=_QuoteSeam())
    _install(session, executor)

    first = asyncio.create_task(_guarded(session.probe_path(7, optimal_input=100)))
    await _guarded(executor.entered.wait())
    second = asyncio.create_task(_guarded(session.probe_path(8, optimal_input=250)))
    for _ in range(10):
        await asyncio.sleep(0)

    assert executor.in_flight == 2, "both probes are in flight at once (no session lock)"
    assert executor.max_in_flight == 2

    hold.set()
    first_report = await first
    second_report = await second

    assert (first_report.path_id, first_report.optimal_input) == (7, 100)
    assert (second_report.path_id, second_report.optimal_input) == (8, 250)
    assert [request.path_id for request in executor.requests] == [7, 8]


@pytest.mark.asyncio
async def test_a_cancelled_probe_aborts_its_own_call_and_leaves_nothing_behind() -> None:
    """A cancelled caller cancels ITS call; the next probe still gets its own report.

    Nothing is queued and no task is retained: the call's await is the whole
    operation, so cancelling it aborts the stage instead of abandoning a result
    for a successor — the reason the session reaper is gone.
    """
    hold = asyncio.Event()
    executor = _ProbeExecutor(hold=hold)
    session = _session(probe_quote=_QuoteSeam())
    _install(session, executor)

    first = asyncio.create_task(_guarded(session.probe_path(7, optimal_input=100)))
    await _guarded(executor.entered.wait())
    first.cancel()
    with pytest.raises(asyncio.CancelledError):
        await first

    assert executor.cancelled == 1, "the cancelled call's own probe await was cancelled"
    assert executor.in_flight == 0, "no call outlives its caller"
    assert session.probe_executors[ProbeCapital.SELF_FUND] is executor, (
        "the executor is still reusable: nothing was stranded"
    )

    hold.set()  # the fake parks every call; release it so the next one can settle
    result = await _guarded(session.probe_path(8, optimal_input=250))
    assert (result.path_id, result.optimal_input) == (8, 250), "not the cancelled call's row"


@pytest.mark.asyncio
async def test_a_capital_swap_during_an_in_flight_probe_strands_nothing() -> None:
    """A second posture builds its own executor; the in-flight call keeps its own.

    The retired lock also protected the executor SWAP. It is unnecessary now: the
    in-flight call holds its own executor reference (and its own channel), so a
    new posture's construction cannot disturb it.
    """
    hold = asyncio.Event()
    self_funded = _ProbeExecutor(hold=hold)
    flash_funded = _ProbeExecutor()
    builds: list[ProbeCapital] = []

    def factory(_owner: Session, capital: ProbeCapital) -> _ProbeExecutor:
        builds.append(capital)
        return flash_funded

    session = _session(probe_quote=_QuoteSeam(), probe_executor_factory=factory)
    _install(session, self_funded)

    funded = asyncio.create_task(_guarded(session.probe_path(7, optimal_input=100)))
    await _guarded(self_funded.entered.wait())

    zero = await _guarded(
        session.probe_path(8, optimal_input=250, capital=ProbeCapital.ZERO_BALANCE)
    )
    assert (zero.path_id, zero.optimal_input) == (8, 250)
    assert builds == [ProbeCapital.ZERO_BALANCE]
    assert session.probe_executors[ProbeCapital.ZERO_BALANCE] is flash_funded

    hold.set()
    self_funded_report = await funded
    assert (self_funded_report.path_id, self_funded_report.optimal_input) == (7, 100)
    assert session.probe_executors[ProbeCapital.SELF_FUND] is self_funded, (
        "the in-flight posture's executor was not replaced under it"
    )


@pytest.mark.asyncio
async def test_a_cancel_while_quoting_never_reaches_the_executor() -> None:
    """A cancel during quoting dispatches no probe, so there is nothing to abort."""
    gate = asyncio.Event()
    seam = _QuoteSeam(gate=gate)
    executor = _ProbeExecutor()
    session = _session(probe_quote=seam)
    _install(session, executor)

    quoting = asyncio.create_task(_guarded(session.probe_path(7, optimal_input=100)))
    await _guarded(seam.entered.wait())
    quoting.cancel()
    with pytest.raises(asyncio.CancelledError):
        await quoting

    assert executor.requests == [], "no request reached the executor"

    gate.set()
    result = await _guarded(session.probe_path(8, optimal_input=250))
    assert (result.path_id, result.optimal_input) == (8, 250)
    assert [request.path_id for request in executor.requests] == [8]


def test_each_session_owns_its_relay_fan_out() -> None:
    """The broadcast fan-out is the session's, never the process's.

    A process-global cache let the second session in an interpreter inherit the
    first one's connections, and a relay URL set that changed mid-run reused a
    stale fan-out. One owner per session is the shape this pins.
    """
    assert _session().relay_fan_out is not _session().relay_fan_out


@pytest.mark.asyncio
async def test_the_relay_fan_out_dials_once_per_url_for_its_owner() -> None:
    dialed, fan_out = _fan_out()
    urls = list(OFFLINE_RELAY.relay_urls)

    await fan_out.resolve(urls)
    await fan_out.resolve(urls)
    assert dialed.urls == urls, "one dial per URL: the owner's cache answers the repeat"

    other_dialed, other = _fan_out()
    await other.resolve(urls)
    assert other_dialed.urls == urls, "a second owner dials its own fan-out"


def test_the_adapter_names_the_core_quote_seam_it_forwards_to() -> None:
    """The session's quote seam IS the core's exact-input quote interface.

    Nothing in the operator layer may re-derive an amount: the actor record's
    default quote seam is the FFI function the dispatch package exports, so a
    driver-side re-derivation would have to replace the record's default (and
    fail this pin).
    """
    assert quote_execution_probe is quote_execution_probe_py
    assert resolved_test_actors(offline_cfg()).probe_quote is quote_execution_probe_py
