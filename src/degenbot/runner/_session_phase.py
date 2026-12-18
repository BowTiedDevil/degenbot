"""The cockpit session's lifecycle FSM: the Rust host's phase table, translated.

:class:`SessionPhase` is the phase VALUE a session carries. It owns no session
state and reads no session field: its whole information is (phase, operation) ->
the host's verdict, read through ``degenbot._ffi.session_phase_next``
(``strategy_host.rs``). The enum translates that verdict and never authors the
transition matrix, and :class:`PhaseError` is the refusal surface an operator
sees.

This unit is a home of its own rather than a section of
:mod:`~degenbot.runner.session` because nothing in it needs a session: the
session's decomposition extracted the three units whose questions are
answerable without its coordination state (this FSM, the construction records
in :mod:`~degenbot.runner._session_construction`, and the process-signal guard
in :mod:`~degenbot.runner._session_signals`), and kept the class itself whole.
"""

from __future__ import annotations

from enum import Enum

from degenbot.arbitrage import session_phase_next


class PhaseError(RuntimeError):
    """Cockpit phase violation: a lifecycle method ran in the wrong phase.

    The session phase machine is ``New -> Started -> Running -> Closed``:
    ``start()`` builds once from ``New`` and is an idempotent no-op on
    ``Started`` re-entry (Running/Closed re-entry raises); ``run()`` requires
    ``Started``; ``enqueue_path`` / ``trigger_discovery`` require ``Running``;
    ``shutdown()`` stays deliberately any-phase and idempotent (the SIGINT
    teardown ordering depends on it).

    The transition table itself is the Rust host's ``SessionPhase``
    (``strategy_host.rs``), read through ``degenbot._ffi.session_phase_next``;
    this exception is the Python surface of its refusals.
    """


class SessionPhase(Enum):
    """Cockpit session phase (the public signal is :class:`PhaseError`).

    Legality is the Rust host's ``SessionPhase`` table (``strategy_host.rs``),
    read through ``degenbot._ffi.session_phase_next``; the enum translates that
    verdict into :class:`PhaseError` and never authors the transition matrix.
    """

    NEW = "new"
    STARTED = "started"
    RUNNING = "running"
    CLOSED = "closed"

    def _next(self, operation: str) -> SessionPhase | None:
        """Return the host's verdict for ``operation`` (``None`` = refused).

        Args:
            operation: The host-side operation name (``start`` / ``run`` /
                ``query`` / ``shutdown``).

        Returns:
            The admitted next phase, or ``None`` when the host refuses the
            operation in this phase.

        """
        next_name = session_phase_next(self.value, operation)
        return None if next_name is None else SessionPhase(next_name)

    def on_start(self) -> SessionPhase:
        """Apply the operator startup move; the host admits it from New/Started.

        Returns:
            The admitted next phase.

        Raises:
            PhaseError: When the current phase refuses the start move.

        """
        next_phase = self._next("start")
        if next_phase is None:
            msg = f"start() in phase {self.value!r} - session can only start from New or Started"
            raise PhaseError(msg)
        return next_phase

    def on_run(self) -> SessionPhase:
        """Apply the main-loop entry move; the host admits it from Started.

        Returns:
            The admitted next phase.

        Raises:
            PhaseError: When the current phase refuses the run move.

        """
        next_phase = self._next("run")
        if next_phase is None:
            msg = f"run() requires phase 'started' (session phase is {self.value!r})"
            raise PhaseError(msg)
        return next_phase

    def on_query(self, method: str) -> SessionPhase:
        """Apply the add-a-path/discovery gate; the host admits it while Running.

        Args:
            method: The operator method name (for the refusal message).

        Returns:
            The admitted next phase.

        Raises:
            PhaseError: When the current phase refuses the query.

        """
        next_phase = self._next("query")
        if next_phase is None:
            msg = f"{method}() needs 'running' (phase is {self.value!r})"
            raise PhaseError(msg)
        return next_phase

    def on_shutdown(self) -> SessionPhase:
        """Apply the teardown move; the host admits it from every phase.

        Returns:
            The admitted next phase.

        Raises:
            PhaseError: When the host table refuses the shutdown move.

        """
        next_phase = self._next("shutdown")
        if next_phase is None:  # pragma: no cover - the host table is total
            msg = f"shutdown() refused in phase {self.value!r}"
            raise PhaseError(msg)
        return next_phase
