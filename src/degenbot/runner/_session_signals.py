"""The session's process-signal guard: SIGINT bound to the one stop funnel.

A cockpit session binds SIGINT so a Ctrl-C stops the Rust pump *immediately*,
even while the main thread is blocked inside ``build_paths``'s synchronous
graph prep / the Rust ``find_paths_rust`` DFS. Python's default SIGINT ->
``KeyboardInterrupt`` mechanism is deferred until that section yields to the
eval loop, so the first Ctrl-C appeared swallowed: the pump (on the shared tokio
runtime, a separate thread) kept running, the operator pressed Ctrl-C again, and
only when ``find_paths`` finally returned did the deferred exception unwind to
``close()`` and stop the pump. The Rust DFS releases the GIL via ``py.detach()``,
so a handler bound this way *can* run even mid-DFS.

:class:`SignalGuard` owns the whole process-global half of that: whether the
handler is installed, the disposition it replaced, and the stop seam it fires.
Its subject is one question — who owns the process SIGINT disposition while this
session runs — answered from a stop callable alone, which is why it is a
collaborator the session composes instead of a section of its class.

The handler is a bound method rather than a closure so the funnel stays a named,
testable seam.
"""

from __future__ import annotations

import contextlib
import signal
from dataclasses import dataclass, field
from typing import TYPE_CHECKING, Any, cast

if TYPE_CHECKING:
    from collections.abc import Callable


@dataclass
class SignalGuard:
    """The process SIGINT disposition of one session's run.

    Installed once per session (idempotent: a second install is a no-op), and
    restored to the disposition it replaced. The stop seam is taken at install
    time, so a guard that was never installed has nothing to fire and nothing to
    restore — the restore is a no-op rather than a clobber of whatever handler a
    later owner bound.
    """

    #: The stop funnel the handler fires (``None`` = uninstalled, or installed
    #: without a stop seam: there was nothing to stop).
    stop: Callable[[], None] | None = None
    #: Whether this guard bound the handler (its own restore precondition).
    installed: bool = False
    #: The disposition that was in place before this guard bound its handler.
    previous: object = field(default=signal.SIG_DFL)

    def install(self, stop: Callable[[], None] | None) -> None:
        """Bind the guard's handler to SIGINT, firing ``stop`` when it arrives.

        A ``None`` stop seam (no started session to stop) and an already-bound
        guard are both no-ops, so the install is safe to re-enter from every
        construction path. ``signal.signal`` only works on the main thread; when
        it refuses, nothing is bound and the caller falls back to the ordinary
        teardown.

        Args:
            stop: The stop funnel to fire on the signal, or ``None`` when there
                is nothing to stop.

        """
        if self.installed or stop is None:
            return
        try:
            self.previous = signal.getsignal(signal.SIGINT)
        except ValueError:
            return
        self.stop = stop
        signal.signal(signal.SIGINT, self.handle)
        self.installed = True

    def handle(self, _signum: int, _frame: object) -> None:
        """Stop through the funnel the instant the signal arrives, then re-raise.

        Args:
            _signum: The signal number (unused).
            _frame: The interrupted frame (unused).

        Raises:
            KeyboardInterrupt: Always — after the stop, so the awaiting coroutine
                unwinds through the session's teardown.

        """
        stop = self.stop
        if stop is not None:
            stop()
        raise KeyboardInterrupt

    def restore(self) -> None:
        """Restore the disposition this guard replaced (a no-op when unbound)."""
        if not self.installed:
            return
        with contextlib.suppress(ValueError, TypeError):
            signal.signal(signal.SIGINT, cast("Any", self.previous))
        self.installed = False
        self.stop = None
