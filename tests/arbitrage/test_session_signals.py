"""F24: the SIGINT guard's bound state is ONE payload (``bound: _Bound | None``).

The process-global half of a cockpit run is one question — who owns the SIGINT
disposition while this session runs — and the guard answers it from a stop
callable alone. The state is either bound (the stop seam and the disposition it
replaced, together) or unbound (neither), so there is no flag to cross-check and
no never-captured sentinel to mistake for a captured one.

Every assertion here is behaviour-pinning: the same dispositions are installed
and restored before and after the reshape.
"""

from __future__ import annotations

import signal

import pytest

from degenbot.runner._session_signals import SignalGuard
from tests.helpers.sigint import restore_sigint_autouse  # ruff: ignore[unused-import] — registers the autouse SIGINT-restore fixture

API = "degenbot.runner._session_signals.signal.signal"


def test_install_binds_once_and_reports_bound() -> None:
    fired: list[str] = []
    guard = SignalGuard()

    guard.install(lambda: fired.append("first"))

    assert guard.bound is not None
    assert signal.getsignal(signal.SIGINT) == guard.handle
    first = guard.bound

    guard.install(lambda: fired.append("second"))

    assert guard.bound is first, "a second install is the deliberate no-op"
    assert signal.getsignal(signal.SIGINT) == guard.handle

    with pytest.raises(KeyboardInterrupt):
        guard.handle(signal.SIGINT, None)
    assert fired == ["first"], "the seam named at the one bind is the seam that fires"


def test_restore_after_install_rebinds_on_a_new_epoch() -> None:
    original = signal.getsignal(signal.SIGINT)
    guard = SignalGuard()
    guard.install(lambda: None)
    first = guard.bound

    guard.restore()

    assert guard.bound is None
    assert signal.getsignal(signal.SIGINT) == original, "restore puts back what it replaced"

    guard.install(lambda: None)

    assert guard.bound is not None
    assert guard.bound is not first, "the new epoch binds its own payload"
    assert signal.getsignal(signal.SIGINT) == guard.handle
    guard.restore()


def test_handle_without_bound_still_raises_keyboard_interrupt() -> None:
    guard = SignalGuard()

    with pytest.raises(KeyboardInterrupt):
        guard.handle(signal.SIGINT, None)

    assert guard.bound is None


def test_getsignal_refusal_propagates(monkeypatch: pytest.MonkeyPatch) -> None:
    """An off-main-thread getsignal refusal must not silently disable the guard."""

    def _refuse(_signum: int) -> object:
        msg = "signal only works in main thread of the main interpreter"
        raise ValueError(msg)

    monkeypatch.setattr("degenbot.runner._session_signals.signal.getsignal", _refuse)
    guard = SignalGuard()

    with pytest.raises(ValueError, match="main thread"):
        guard.install(lambda: None)

    assert guard.bound is None


def test_a_failed_bind_leaves_the_guard_unbound(monkeypatch: pytest.MonkeyPatch) -> None:
    def _refuse(_signum: int, _handler: object) -> None:
        msg = "signal only works in main thread of the main interpreter"
        raise ValueError(msg)

    monkeypatch.setattr(API, _refuse)
    fired: list[str] = []
    guard = SignalGuard()

    with pytest.raises(ValueError, match="main thread"):
        guard.install(lambda: fired.append("stop"))

    assert guard.bound is None, "a refused bind leaves nothing half-bound"
    guard.restore()
    with pytest.raises(KeyboardInterrupt):
        guard.handle(signal.SIGINT, None)
    assert fired == []
