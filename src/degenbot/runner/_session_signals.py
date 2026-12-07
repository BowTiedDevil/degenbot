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

:class:`SignalGuard` owns the whole process-global half of that: the disposition
it replaced and the stop seam it fires. Its subject is one question — who owns
the process SIGINT disposition while this session runs — answered from a stop
callable alone, which is why it is a collaborator the session composes instead
of a section of its class.

The handler is a bound method rather than a closure so the funnel stays a named,
testable seam.
"""

from __future__ import annotations

import contextlib
import signal
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from collections.abc import Callable


@dataclass(frozen=True)
class _Bound:
    """One binding: the stop seam a handler fires and the disposition it replaced.

    The two facts travel together because neither is meaningful alone: the seam
    exists to fire while the handler is bound, and the replaced disposition
    exists to be put back when it is not.
    """

    stop: Callable[[], None]
    previous: Any


@dataclass
class SignalGuard:
    """The process SIGINT disposition of one session's run.

    The state IS :attr:`bound`: bound (both facts) or unbound (neither). The
    payload is assigned only after the handler is in place, so a refused bind
    leaves the guard unbound rather than half-bound, and the restore's
    precondition is the payload's absence rather than a flag to cross-check.
    """

    #: The binding this guard holds (``None`` = unbound: nothing to fire and
    #: nothing to restore).
    bound: _Bound | None = None

    def install(self, stop: Callable[[], None]) -> None:
        """Bind the guard's handler to SIGINT, firing ``stop`` when it arrives.

        An already-bound guard is a no-op, so the install is safe to re-enter
        from every construction path. The disposition in place is captured
        first, and a guard that cannot read it binds nothing.

        ``signal.signal`` only works on the main thread, and its refusal
        PROPAGATES: there is no fallback handler and there is no half-bound
        guard, because the payload is assigned only once the bind answered.

        Args:
            stop: The stop funnel to fire on the signal.

        """
        if self.bound is not None:
            return
        try:
            previous = signal.getsignal(signal.SIGINT)
        except ValueError:
            return
        signal.signal(signal.SIGINT, self.handle)
        self.bound = _Bound(stop=stop, previous=previous)

    def handle(self, _signum: int, _frame: object) -> None:
        """Stop through the funnel the instant the signal arrives, then re-raise.

        Args:
            _signum: The signal number (unused).
            _frame: The interrupted frame (unused).

        Raises:
            KeyboardInterrupt: Always — after the stop, so the awaiting coroutine
                unwinds through the session's teardown.

        """
        bound = self.bound
        if bound is not None:
            bound.stop()
        raise KeyboardInterrupt

    def restore(self) -> None:
        """Restore the disposition this guard replaced (a no-op when unbound)."""
        bound, self.bound = self.bound, None
        if bound is not None:
            with contextlib.suppress(ValueError, TypeError):
                signal.signal(signal.SIGINT, bound.previous)
