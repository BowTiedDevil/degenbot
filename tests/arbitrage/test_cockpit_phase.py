"""Typed cockpit phase machine.

The driver cockpit enforces its startup ordering through a ``SessionPhase``
machine: New -> Started -> Running -> Closed. Illegal sequencing raises
:class:`~degenbot.runner._session_phase.PhaseError` instead of failing obscurely, and
``shutdown()`` stays deliberately any-phase/idempotent (the SIGINT teardown
ordering depends on it).

Driven through the session lifecycle over the cockpit's one construction seam;
no anvil, no live RPC.
"""

from __future__ import annotations

import pytest

from degenbot.runner._session_phase import PhaseError, SessionPhase
from tests.helpers.seam import session_phase_next
from tests.helpers.session import session_for_test
from tests.helpers.sigint import restore_sigint_autouse  # ruff: ignore[unused-import] — registers the autouse fixture


class TestPhaseMachine:
    async def test_enqueue_path_before_run_raises_phase_error(self) -> None:
        async with session_for_test() as session:
            with pytest.raises(PhaseError):
                await session.enqueue_path([], directions=None)

    async def test_trigger_discovery_before_run_raises_phase_error(self) -> None:
        async with session_for_test() as session:
            with pytest.raises(PhaseError):
                await session.trigger_discovery()

    async def test_double_run_raises_phase_error(self) -> None:
        async with session_for_test() as session:
            await session.run()
            with pytest.raises(PhaseError):
                await session.run()

    async def test_start_on_a_started_session_is_a_no_op(self) -> None:
        session = session_for_test()
        actors = session.actors

        first = await session.start()
        second = await session.start()

        assert first is session
        assert second is session
        assert session.actors is actors, "start() must not rebuild the actors"

    async def test_shutdown_before_start_does_not_raise(self) -> None:
        session = session_for_test()
        await session.shutdown()

    async def test_closed_session_cannot_run(self) -> None:
        session = session_for_test()
        async with session:
            await session.run()
        # __aexit__ -> close() -> shutdown() -> Closed: run() is now a typed error.
        with pytest.raises(PhaseError):
            await session.run()

    async def test_closed_session_cannot_enqueue(self) -> None:
        session = session_for_test()
        async with session:
            pass
        with pytest.raises(PhaseError):
            await session.enqueue_path([], directions=None)


_MOVES = {
    "start": lambda phase: phase.on_start,
    "run": lambda phase: phase.on_run,
    "query": lambda phase: lambda: phase.on_query("enqueue_path"),
    "shutdown": lambda phase: phase.on_shutdown,
}


class TestPhaseTableTranslation:
    """The phase unit translates the Rust host's table and never authors it.

    Legality is the host's (``degenbot._ffi.session_phase_next``); the enum
    answers that verdict — the admitted phase, or a :class:`PhaseError` naming
    the phase it refused in. Pinned on the unit itself (the cockpit and owner
    suites drive it through the session lifecycle) so the translation has a
    characterization of its own, independent of who calls it.
    """

    @pytest.mark.parametrize("phase", list(SessionPhase))
    @pytest.mark.parametrize("operation", list(_MOVES))
    def test_every_move_answers_the_host_table(self, phase: SessionPhase, operation: str) -> None:
        expected = session_phase_next(phase.value, operation)
        move = _MOVES[operation](phase)
        if expected is None:
            with pytest.raises(PhaseError, match=phase.value):
                move()
            return
        assert move() is SessionPhase(expected)

    def test_the_query_refusal_names_the_operator_method(self) -> None:
        with pytest.raises(PhaseError, match="trigger_discovery"):
            SessionPhase.STARTED.on_query("trigger_discovery")
