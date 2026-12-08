"""Logging configuration for the degenbot package.

This module owns two concerns:

1. The package logger (``degenbot.logging``) for Python-side records.
2. The **Rust bridge** loggers that the Rust core's ``tracing`` subscriber
   forwards records into.

Rust ``tracing`` events — and ``log::`` records, bridged into ``tracing`` by
``tracing_log::LogTracer`` — are forwarded to Python ``logging`` by the
``PythonLogLayer`` installed by ``init_logging_subscriber`` in
``rust/crates/shells/degenbot-python/src/python_log_layer.rs`` during the explicit
``driver_boot()`` call (module init registers symbols only, and ``Bot``
triggers the boot at construction). The layer derives each record's Python
logger name from the Rust
target (``::`` → ``.``): an event for ``degenbot_bot::bot_core::block_pump``
lands on the Python logger ``degenbot_bot.bot_core.block_pump``.

Without base config those records are silent: the crate-root loggers
(``degenbot_bot``, ``degenbot_core``, ``degenbot_rs``, ``degenbot_rpc``,
``degenbot_decoders``, ``degenbot_uniswap``) inherit the root logger's default
``WARNING`` level and have no handler, so every forwarded ``INFO``/``DEBUG``
record is dropped at the Python logger-level gate *before* reaching a handler
(and ``WARN``/``ERROR`` only escape via stdlib ``lastResort`` on stderr,
bypassing this module's stdout handler and format).

The fix lives here, in the base config that runs at ``import degenbot`` time —
*before* any Rust code logs (Rust logs fire only once a pump/verify/register
operation runs, never during import). Configuring the crate-root loggers up
front at the lowered level makes forwarded records visible with no caller
wiring. The Rust-side ``tracing`` ``EnvFilter`` (``RUST_LOG``) is the first
gate; Python ``logging`` is the second. The level that base config installs is
decided by :func:`base_log_level` when :func:`apply_base_log_level` runs, not
frozen into a module constant, so the import installs the process default and
a later caller can install another.
"""

import atexit
import enum
import io
import logging
import logging.handlers
import os
import queue
import sys
from collections.abc import Callable
from typing import Any, TextIO, cast

"""
Create a global logger instance.
"""

logger = logging.getLogger(__name__)
logger.propagate = False


# The real stdout writer — owned SOLELY by the ``QueueListener`` thread below
# (never attached directly to any logger). When stdout is piped (e.g. the
# bot driver ``run_bot.sh`` redirects stdout as
# ``> >(tee -a "$LOG" > /dev/null) 2>&1``), ``sys.stdout`` is block-buffered;
# ``StreamHandler.emit`` then calls ``stream.flush()`` which blocks on a full
# pipe or on the ``BufferedWriter._write_lock`` futex under concurrent writers
# — holding the GIL across the I/O wait. The Rust ``PythonLogLayer`` flushes
# each batch to Python ``logging`` under one ``Python::attach`` and runs the
# full Python ``logging`` pipeline under it, so a slow stdout flush stalls every
# thread waiting on the GIL (the asyncio main loop, the pump's tokio worker).
# The ``QueueHandler``/``QueueListener`` pair below decouples producers from
# the slow writer: producers do a fast non-blocking ``put_nowait`` (no stream
# I/O, no GIL held across slow writes); the listener thread is the only thread
# that ever calls ``stream.flush()`` (single writer → no lock contention,
# slow ``os.write`` blocks only the listener thread whose sole job is
# writing). See ``tests/test_rust_logging_bridge.py`` (the
# ``QueueHandler-not-StreamHandler`` + listener-drains guards).
class _LiveStdoutStreamHandler(logging.StreamHandler[TextIO]):
    """The console writer — resolves ``sys.stdout`` at emit time, never pins it.

    A pinned stream is a pytest-teardown hazard: this module is imported while
    pytest's global capture owns ``sys.stdout`` (an ``EncodedFile`` over a temp
    file), and pytest closes that object when the capture tears down (each
    xdist worker's session end). Any record the ``QueueListener`` flushes after
    that dies in ``StreamHandler.emit`` with ``ValueError: I/O operation on
    closed file`` — ``Handler.handleError`` prints the ``--- Logging error ---``
    block straight to the real stderr and swallows it, so the suite stays green
    while the console pipeline is broken (observed at the tail of ``just
    test-python``). Resolving at emit time lands each record in whatever stream
    is CURRENT: pytest's open capture during the session (visible in a failing
    test's captured output), the real stdout after teardown.

    The single-writer/GIL rationale of the queue pair below is unchanged: this
    remains the one stream writer, owned by the listener thread.
    """

    def __init__(self) -> None:
        # ``StreamHandler.__init__`` assigns ``self.stream``, which a
        # property-only subclass cannot accept — ``logging._StderrHandler`` is
        # the stdlib precedent for exactly this shape.
        logging.Handler.__init__(self)

    # ``StreamHandler`` declares ``stream`` as a writable attribute assigned in
    # its ``__init__``; emit-time resolution needs a read-only property. This
    # mirrors stdlib ``logging._StderrHandler``, which overrides the same
    # attribute with a property — ty cannot model the stdlib's own shape.
    @property
    def stream(self) -> TextIO:  # ty: ignore[incompatible-property-override]
        current = sys.stdout
        if current is not None and not current.closed:
            return cast("TextIO", current)
        # The active stdout is closed (post-teardown) or None (pythonw /
        # interpreter shutdown): fall back to the process original so the
        # record stays visible rather than erroring. When even that is gone,
        # hand back a throwaway sink — a dropped tail record beats a
        # ``--- Logging error ---`` spray from a dying interpreter.
        for candidate in (sys.__stdout__, sys.stderr):
            if candidate is not None and not candidate.closed:
                return cast("TextIO", candidate)
        return io.StringIO()


_STDOUT_HANDLER = _LiveStdoutStreamHandler()

#: The closed target domains (ADR-043 §3). A Rust record's logger name is its
#: target with `::` dotted (`degenbot::solver` → `degenbot.solver`), so the
#: domain is the first segment in this set; a Python module name has no domain
#: segment and falls back to its own last segment.
_DOMAIN_AREAS = frozenset({
    "state",
    "path",
    "solver",
    "sim",
    "pump",
    "exec",
    "verify",
    "ingest",
    "rpc",
    "aave",
    "diag",
})


def _area_for(logger_name: str) -> str:
    """Derive the console area prefix from a record's logger name.

    Returns:
        The first logger-name segment that is a routed domain area (skipping
        the root `degenbot` segment); the deepest segment when none match.

    """
    parts = logger_name.split(".")
    for part in parts[1:] if len(parts) > 1 else parts:
        if part in _DOMAIN_AREAS:
            return part
    return parts[-1] if parts else logger_name


def _short_level(levelname: str) -> str:
    return "WARN" if levelname == "WARNING" else levelname


class _AreaFormatter(logging.Formatter):
    """Console line: `LEVEL [area] message`.

    The area is derived from the *record's logger name* — the closed domain
    target for bridged Rust records, the owning module for Python-side ones —
    never from an in-message `[tag]` prefix. ADR-043 §7: the target is the
    single source of the area, so a message carries no routing information of
    its own and there is exactly one thing to change when a record moves
    between areas.
    """

    def format(self, record: logging.LogRecord) -> str:
        return f"{_short_level(record.levelname)} [{_area_for(record.name)}] {record.getMessage()}"


_STDOUT_HANDLER.setFormatter(_AreaFormatter())

# In-process queue + listener. ``SimpleQueue`` is ``thread.Lock``-based (no
# ``Condition``, no notifier thread) — ``put_nowait`` is a few microseconds and never
# blocks. ``respect_handler_level=True`` so the listener still honors each
# destination handler's level (mirrors direct-emit semantics).
_LOG_QUEUE: queue.SimpleQueue[Any] = queue.SimpleQueue()
_QUEUED_HANDLER = logging.handlers.QueueHandler(_LOG_QUEUE)
_LOG_LISTENER = logging.handlers.QueueListener(
    _LOG_QUEUE,
    _STDOUT_HANDLER,
    respect_handler_level=True,
)


class _ConsoleArm(enum.Enum):
    """Whether the console listener's writer thread is armed."""

    STOPPED = enum.auto()
    RUNNING = enum.auto()


class _ConsolePipeline:
    """The console listener's arming, with both transitions idempotent.

    The listener cannot arbitrate this itself: ``stop()`` clears ``_thread`` and
    then joins it unguarded, so a stop-after-stop raises ``AttributeError`` on
    3.12 (upstream guards that from 3.13, gh-114706), and ``start()`` refuses a
    double arm only from 3.15. Two drivers stop this listener — pytest's
    ``pytest_sessionfinish`` while capture is still open, then ``atexit`` — so
    the arm lives here, where the second call is a no-op on every supported
    version.
    """

    def __init__(
        self,
        listener_factory: Callable[[], logging.handlers.QueueListener] | None = None,
    ) -> None:
        """Start unarmed; :meth:`start` is what installs the writer thread.

        ``listener_factory`` builds the listener this pipeline arms — the
        module's console listener by default. A test that exercises the arming
        supplies its own listener over its own queue and handlers, so its
        stop/start cycles cannot reach the console other tests log through.
        """
        self.arm: _ConsoleArm = _ConsoleArm.STOPPED
        self._listener = _LOG_LISTENER if listener_factory is None else listener_factory()

    def start(self) -> None:
        """Arm the console writer thread. A no-op while it is already armed."""
        if self.arm is _ConsoleArm.RUNNING:
            return
        self._listener.start()
        self.arm = _ConsoleArm.RUNNING

    def stop(self) -> None:
        """Drain the console queue, then stop the writer thread.

        A no-op when the thread is already gone. The arm flips before the join,
        so a raise inside the stdlib ``stop()`` never leaves this object
        believing a thread is still armed.
        """
        if self.arm is _ConsoleArm.STOPPED:
            return
        self.arm = _ConsoleArm.STOPPED
        self._listener.stop()


_console_pipeline = _ConsolePipeline()
_console_pipeline.start()


# ``atexit`` rather than ``__del__``: ``QueueListener``'s thread is a daemon
# by default, so without an explicit ``stop()`` the listener could be torn
# down by interpreter shutdown while a queued record is mid-``emit`` → a
# truncated final log line. ``atexit`` drains the queue before shutdown.
#
# The drain itself goes through this module's one pipeline object rather than
# the listener's own bound ``stop``: the session end usually stopped the same
# listener first, and that second, unguarded stop raises from an ``atexit``
# callback, where its ``AttributeError`` is printed and swallowed as unraisable.
atexit.register(_console_pipeline.stop)

logger.addHandler(_QUEUED_HANDLER)

#: The Rust crate-root Python logger names that the forwarding layer maps
#: ``tracing`` events into. Each Rust target ``degenbot_<crate>::...`` maps to
#: the Python logger ``degenbot_<crate>.<...>``; the dotted crate root is the
#: top ancestor
#: whose level and handlers gate every descendant record, so configuring only
#: the root is sufficient (:func:`configure_rust_bridge_loggers`).
RUST_BRIDGE_LOGGER_NAMES = (
    "degenbot_bot",
    "degenbot_core",
    # The PyO3 binding crate lives in ``crates/shells/degenbot-python/`` but its
    # Cargo ``name`` is ``degenbot_rs`` (set in its ``Cargo.toml``), so every
    # bare ``log::info!`` in that crate (``verify.rs``, ``register.rs``,
    # ``json.rs``) emits under ``degenbot_rs::...`` → Python logger
    # ``degenbot._ffi.<...>``. A previous entry of ``degenbot_python`` matched
    # the directory name, which no Rust target ever uses — the ``[verify]``
    # success/failure lines and the register/snapshot logs were dropped.
    "degenbot_rs",
    "degenbot_rpc",
    "degenbot_decoders",
    "degenbot_uniswap",
    # The in-process sim engine + the settlement-arbitrage strategy. The divergence probe
    # (``[sim-divergence]``) + the bridge-probe
    # (``[bridge-probe]``) emit events from these crates; without configuring
    # the crate-root here their records are dropped at the Python logger-level
    # gate before reaching a handler (silent even with the env var on).
    "degenbot_simulation",
    "degenbot_arbitrage",
    # The in-process backrun strategy driver (tx 0x3dcfe follow-up): the
    # frame-decision INFO line (``degenbot_strategy.backrun_driver.driver_loop``)
    # and the connector-index boot line dropped at this gate before the
    # crate root was configured here.
    "degenbot_strategy",
    # The third-party alloy umbrella (alloy_pubsub::service reconnect WARNs,
    # alloy-provider transport ERRORs). The console EnvFilter already caps
    # alloy at WARN (its INFO/DEBUG are throttled — see the Rust
    # logging_parity pins), so only genuine failures cross here. Without this
    # root the records fall through to stdlib ``lastResort`` and print RAW on
    # stderr with no format and no capture safety — the vector behind the
    # raw ``Reconnection attempt …`` lines at the tail of a pytest run whose
    # leaked pubsub task outlived the session. Queueing them gives the same
    # single-writer capture-safe path every other bridged record takes.
    "alloy",
)

#: The Python package-tree root whose descendants include Python-side modules
#: that log via ``logging.getLogger(__name__)`` (a ``degenbot.<area>.<module>``
#: name). These inherit from the ``degenbot`` package logger — a SIBLING of
#: ``degenbot.logging`` (which has ``propagate = False``), not an ancestor — so
#: without configuring the ``degenbot`` root here their INFO records fall
#: through to the stdlib root (WARNING, no handler) and are dropped. A
#: recurring-verify driver that logged under this package lost its whole INFO
#: stream this way: the run detected drift, emitted nothing, and 0 hits
#: appeared across all 27 permutation runs. Configuring the ``degenbot``
#: package root with the same stdout handler + INFO level makes the subtree
#: visible.
PY_PACKAGE_ROOT_LOGGER_NAMES = ("degenbot",)


def configure_rust_bridge_loggers() -> None:
    """Attach the console handler + the no-propagate stance to every bridged logger.

    The Rust crate roots get the same stdout handler and format every other
    record takes, so a ``tracing`` event is visible through the package's
    stream. ``propagate = False`` mirrors the package-logger convention: the
    crate-root handler already guarantees visibility, so records never also fan
    out to the root logger (which would either duplicate against a caller's root
    handler or limp through stdlib ``lastResort`` on stderr without the degenbot
    format).

    The ``degenbot`` package root is configured the same way so the
    ``degenbot.<area>.<module>`` loggers created via
    ``logging.getLogger(__name__)`` are visible at INFO: they inherit from this
    package logger, a SIBLING of ``degenbot.logging``, so without it their
    records fall through to the stdlib root (WARNING, no handler). A
    recurring-verify driver that logged under this package lost its whole INFO
    stream this way: the run detected drift, emitted nothing, and 0 hits appeared
    across all 27 permutation runs.

    Idempotent: a logger that already carries the queued handler is left alone, so
    a second call never double-emits a record.
    """
    for name in (*RUST_BRIDGE_LOGGER_NAMES, *PY_PACKAGE_ROOT_LOGGER_NAMES):
        bridged = logging.getLogger(name)
        if _QUEUED_HANDLER not in bridged.handlers:
            bridged.addHandler(_QUEUED_HANDLER)
        bridged.propagate = False


# Import time is early enough by construction: no Rust path logs before
# pump/verify/register time, and ``log::`` never fires at import, so no bridged
# record can precede this call.
configure_rust_bridge_loggers()


def flush_console_log() -> None:
    """Block until every record queued so far has reached the console writer.

    A ``QueueListener`` has no flush of its own. :meth:`_ConsolePipeline.stop`
    drains the queue and joins the writer thread; :meth:`_ConsolePipeline.start`
    re-arms the same queue/handler pair. That pair of calls is the drain
    barrier: emit, flush, then assert on whatever stream the writer resolved at
    emit time. Safe to call when the queue is empty, and safe to call
    repeatedly.

    The first :meth:`_ConsolePipeline.start` is not redundant: ``stop()`` on a
    listener that is already stopped is a no-op, so a barrier called on a
    parked pipeline would skip the drain and leave the queued records to be
    written by whoever arms the listener next — into a capture that is no
    longer the one that produced them. Arming first makes the drain happen
    inside the barrier in every arm state.
    """
    _console_pipeline.start()
    _console_pipeline.stop()
    _console_pipeline.start()


def set_log_level(level: int) -> None:
    """Set the degenbot + Rust-bridge log level from one knob.

    Mirrors the historical conftest behaviour of bumping the package logger to
    ``DEBUG`` for the test run, extended to cover the Rust bridge loggers so
    Rust ``debug!`` records are not left behind by the base level applied at
    import. Lowering the level here is effective because no Rust path logs at
    import time. The queued handler keeps whatever level the base config gave
    it (see :func:`apply_base_log_level`); only the knob path lowers that too.
    """
    logger.setLevel(level)
    for name in RUST_BRIDGE_LOGGER_NAMES:
        logging.getLogger(name).setLevel(level)
    for name in PY_PACKAGE_ROOT_LOGGER_NAMES:
        logging.getLogger(name).setLevel(level)


def base_log_level() -> int:
    """Resolve the console level this process asks for, when it is asked for.

    ``DEGENBOT_DEBUG`` is a logging-plumbing signal, the same class as
    ``RUST_LOG``: it says where records go, not how the bot is configured. It
    read into a module constant, the level is decided
    before any caller can speak and no caller can change it afterwards; reading
    it here makes the answer belong to whoever applies the level.

    Returns:
        ``logging.DEBUG`` when the knob is set to a true word, else
        ``logging.INFO``.

    """
    if os.environ.get("DEGENBOT_DEBUG", "").lower() in {"1", "true", "yes"}:
        return logging.DEBUG
    return logging.INFO


def apply_base_log_level() -> None:
    """Install the ``DEGENBOT_DEBUG``-derived level on every degenbot logger.

    Runs once at import -- before any Rust record can exist, since ``log::``
    fires at pump/verify/register time and never during import -- and again
    for any caller that changes the environment afterwards. The queued
    handler's level moves with the loggers': it is the ceiling every record
    passes on its way to the listener, so a logger-only level would leave the
    import-time ceiling standing and the knob a no-op for the records it
    names.
    """
    level = base_log_level()
    _QUEUED_HANDLER.setLevel(level)
    set_log_level(level)


apply_base_log_level()
