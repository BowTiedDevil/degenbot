"""F10: the boot is ONE atomic payload, and a refused boot stops its own engine.

The session assigns a frozen :class:`~degenbot.runner._session_construction.SessionBoot`
once, on success. A boot refused after it built the actor record closes that
engine at the failure site — ``BotRunner.__aenter__`` never runs ``__aexit__`` on a
failed ``start()``, so nothing else holds the stop duty — and assigns nothing, so
the phase stays ``New`` and a retry rebuilds.
"""

from __future__ import annotations

from typing import Any

import pytest

from degenbot.runner import BotRunner
from degenbot.runner._session_phase import PhaseError, SessionPhase
from degenbot.runner._session_signals import SignalGuard
from degenbot.runner.session import Session
from tests.fakes.engine import FakeEngineRegistry
from tests.helpers.boot_actors import FakeAsyncW3
from tests.helpers.session import injected_test_actors, offline_cfg, session_for_test
from tests.helpers.sigint import restore_sigint_autouse  # ruff: ignore[unused-import] — registers the autouse SIGINT-restore fixture


class _SubscribingRefusal(FakeEngineRegistry):
    """A registry whose pre-resume ritual subscribes the pump, then refuses.

    The real ``EngineRegistry.start`` subscribes before it verifies the config, so
    its refusals arrive with the subscription already live: the engine's stop
    duty outlives the failed call.
    """

    def start(self, node_http: str, node_ws: str, *, verify_state_view: str | None = None) -> int:
        super().start(node_http, node_ws, verify_state_view=verify_state_view)
        self.engine.start(node_http, node_ws, verify_state_view)
        msg = "verify config refused after the subscription"
        raise RuntimeError(msg)


class _FlakyBlockProvider(FakeAsyncW3):
    """The provider double whose first head-block fetch answers nothing."""

    def __init__(self) -> None:
        super().__init__()
        self.block_calls = 0

    async def get_block(self, block_identifier: str):
        self.block_calls += 1
        if self.block_calls == 1:
            return None
        return await super().get_block(block_identifier)


def _runner(*, sigint: bool = False, **overrides: Any) -> BotRunner:
    """A real ``BotRunner`` on the production start path over the fake trio."""
    return BotRunner(
        offline_cfg(),
        actors=injected_test_actors(settlement_arm=True, **overrides),
        install_sigint=sigint,
    )


async def test_a_boot_failure_after_the_engine_subscribed_stops_the_engine() -> None:
    registry = _SubscribingRefusal()
    runner = _runner(engine_registry=registry)

    with pytest.raises(RuntimeError, match="refused after the subscription"):
        await runner.start()

    session = runner.session
    assert registry.engine.subscribe_calls, "the pump subscribed before the refusal"
    assert registry.engine.stop_calls == 1, (
        "a boot refused after the subscription must close the engine it started"
    )
    assert session.boot is None
    assert session.phase is SessionPhase.NEW


async def test_a_failed_boot_leaves_no_boot_payload() -> None:
    runner = _runner(async_w3=_FlakyBlockProvider())

    with pytest.raises(RuntimeError, match="Failed to fetch the latest block"):
        await runner.start()

    session = runner.session
    assert session.phase is SessionPhase.NEW
    assert session.boot is None
    assert session.actors is None
    assert session.dispatcher is None
    assert session.readiness is None
    assert session.relay_posture is None
    assert session.settlement_active is False


async def test_a_failed_boot_stops_through_the_one_engine_close() -> None:
    registry = FakeEngineRegistry()
    runner = _runner(async_w3=_FlakyBlockProvider(), engine_registry=registry)

    with pytest.raises(RuntimeError, match="Failed to fetch the latest block"):
        await runner.start()

    assert registry.engine.stop_calls == 1, (
        "the failure-site stop is the session's one engine close"
    )


def _refused_handler_install(monkeypatch: pytest.MonkeyPatch) -> None:
    """Make the guard's bind refuse the way ``signal.signal`` does off-main-thread."""

    def _refuse(_self: SignalGuard, _stop: Any) -> None:
        msg = "signal only works in main thread of the main interpreter"
        raise ValueError(msg)

    monkeypatch.setattr(SignalGuard, "install", _refuse)


async def test_a_handler_install_refusal_stops_the_engine_and_leaves_no_payload(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The bind joins the boot's one protected region.

    ``SignalGuard.install`` propagates ``signal.signal``'s main-thread refusal, and it
    runs while the engine is already live: a bind that escaped uncaught would leave
    a boot payload on a still-``New`` session with the engine running, so the retry
    would leak the first engine.
    """
    _refused_handler_install(monkeypatch)
    registry = FakeEngineRegistry()
    runner = _runner(sigint=True, engine_registry=registry)

    with pytest.raises(ValueError, match="main thread"):
        await runner.start()

    session = runner.session
    assert session.boot is None
    assert session.phase is SessionPhase.NEW
    assert registry.engine.stop_calls == 1, "the boot closes the engine it started"


async def test_a_retried_boot_after_a_handler_refusal_boots_the_closed_engine(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A failed bind assigns nothing, so the retry rebuilds from ``New``."""
    registry = FakeEngineRegistry()
    runner = _runner(sigint=True, engine_registry=registry)
    _refused_handler_install(monkeypatch)

    with pytest.raises(ValueError, match="main thread"):
        await runner.start()

    monkeypatch.undo()
    await runner.start()

    session = runner.session
    assert session.phase is SessionPhase.STARTED
    assert session.boot is not None
    assert session.boot.actors.engine_registry is registry
    assert registry.engine.stop_calls == 1, "the refusal closed the one engine the retry booted"
    assert session.signals.bound is not None, "the retry's bind owns the SIGINT disposition"
    session.signals.restore()


async def test_a_retried_boot_builds_one_engine() -> None:
    registry = FakeEngineRegistry()
    runner = _runner(async_w3=_FlakyBlockProvider(), engine_registry=registry)

    with pytest.raises(RuntimeError, match="Failed to fetch the latest block"):
        await runner.start()

    await runner.start()

    session = runner.session
    assert session.phase is SessionPhase.STARTED
    assert session.boot is not None
    assert session.boot.actors.engine_registry is registry
    assert len(registry.start_calls) == 1, "the retried boot started the one engine"


async def test_a_retried_boot_arms_diagnostics_once(monkeypatch: pytest.MonkeyPatch) -> None:
    armed: list[str] = []

    def _record(_cfg: Any) -> list[str]:
        armed.append("armed")
        return []

    monkeypatch.setattr("degenbot.runner.session.arm_diagnostics", _record)
    runner = _runner(async_w3=_FlakyBlockProvider())

    with pytest.raises(RuntimeError, match="Failed to fetch the latest block"):
        await runner.start()
    await runner.start()

    assert armed == ["armed"], "the diag harnesses arm once per session, not per attempt"


async def test_phase_is_started_iff_the_boot_payload_is_present() -> None:
    fresh = Session(offline_cfg())
    assert fresh.phase is SessionPhase.NEW
    assert fresh.boot is None

    runner = _runner()
    with pytest.raises(RuntimeError, match="Failed to fetch the latest block"):
        await _runner(async_w3=_FlakyBlockProvider()).start()
    await runner.start()

    session = runner.session
    assert session.phase is SessionPhase.STARTED
    assert session.boot is not None

    await session.run()
    assert session.phase is SessionPhase.RUNNING
    assert session.boot is not None

    await session.shutdown()
    assert session.phase is SessionPhase.CLOSED
    assert session.boot is not None, "teardown keeps the payload the run was built from"

    never_booted = Session(offline_cfg())
    await never_booted.shutdown()
    assert never_booted.boot is None

    assert session_for_test().boot is not None


async def test_an_unbooted_session_refuses_its_booted_verbs_with_one_error() -> None:
    session = Session(offline_cfg())

    with pytest.raises(PhaseError, match="boot payload"):
        assert session.booted
    with pytest.raises(PhaseError, match="boot payload"):
        await session.build_pipeline()
    with pytest.raises(PhaseError, match="boot payload"):
        await session.build_consumer()
    with pytest.raises(PhaseError, match="boot payload"):
        session.trim_python_state()
    with pytest.raises(PhaseError, match="boot payload"):
        session.drop_bot()
