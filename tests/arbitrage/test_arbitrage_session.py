"""Tests for the cockpit session and the ``BotRunner`` operator shell.

The session a boot builds owns the coordination state (the actors, the
dispatcher, the block clock, the pipelines, the lifecycle FSM); ``BotRunner``
exposes the operator verbs — ``start / run / enqueue_path /
trigger_discovery / shutdown`` — over it. The startup policy itself
(consumer-attach -> ``resume()`` -> watch-attach -> registration -> main loop)
is the run ritual's, and the engine ordering inside it is the Rust driver's.

Two seams, each with one job:

* the PRODUCTION start path over the frozen DI record
  (``BotRunner(cfg, actors=InjectedActors(...))``) — the boot gate, the actor
  resolution, the block fetch, and the engine's pre-resume ritual;
* the cockpit's construction seam (``session_for_test(...)``, i.e.
  ``Session.for_test``) — a started session whose run-phase facets a test
  drives without the boot I/O.

The full handshake is I/O-bound (live RPC/WS/DB), so these tests inject fakes
for the actor trio + the module functions (path_builder, consumer).
"""

from __future__ import annotations

import asyncio
import contextlib
import gc
import signal
import warnings
from dataclasses import dataclass
from typing import Any

import pytest

from degenbot.arbitrage.engine_registry import ArbitrageEngine
from degenbot.dispatch import Dispatcher, SessionConsumer
from degenbot.exceptions import VerificationMismatchError, VerificationRpcError
from degenbot.runner import BotRunner
from degenbot.runner._relay_posture import RelayPosture
from degenbot.runner._run_ritual import RunRitual
from degenbot.runner.build_paths import ConstructionContext
from degenbot.runner._session_phase import PhaseError, SessionPhase
from degenbot.runner.session import Session
from tests.deadlock_guard import DEADLOCK_GUARD_S
from tests.fakes.bot import FakeBot, RecordingPyBot
from tests.fakes.engine import FakeEngine, FakeEngineRegistry
from tests.helpers.boot_actors import FakeAsyncW3, quiet_report_coro
from tests.helpers.session import (
    injected_test_actors,
    offline_cfg,
    session_for_test,
)
from tests.helpers.session_drive import offline_executor
from tests.helpers.sigint import restore_sigint_autouse  # ruff: ignore[unused-import] — registers the autouse fixture


def _runner(**overrides: Any) -> BotRunner:
    """A real ``BotRunner`` on the production start path over the fake trio."""
    install_sigint = overrides.pop("install_sigint", True)
    return BotRunner(
        offline_cfg(),
        actors=injected_test_actors(settlement_arm=True, **overrides),
        install_sigint=install_sigint,
    )


class _Recorder:
    """Records call order via an injected events list; returns a coroutine
    answering the typed quiet-end consumer report.

    The append fires synchronously at __call__ time (i.e. at ``create_task``
    argument evaluation for the consumer, or at the ``await`` for the path
    builder), so the recorded order reflects run()'s call sequence, not the
    consumer task's lazy execution.
    """

    def __init__(self, events: list[str], tag: str) -> None:
        self._events = events
        self._tag = tag

    def __call__(self, *args: Any, **kwargs: Any) -> Any:
        self._events.append(self._tag)
        return quiet_report_coro()


class TestBotRunnerStart:
    async def test_start_orchestrates_pre_resume_ritual(self) -> None:
        events: list[str] = []
        bot = FakeBot()
        engine_registry = FakeEngineRegistry(backfill_target=12_000)
        async_w3 = FakeAsyncW3()

        runner = _runner(
            bot=bot,
            engine_registry=engine_registry,
            async_w3=async_w3,
            path_builder=_Recorder(events, "path_builder"),
            consumer=_Recorder(events, "consumer"),
            relay_posture=RelayPosture(relay_urls=["http://offline-test.relay"]),
        )

        await runner.start()

        # engine_registry.start called with cfg's node URLs
        assert len(engine_registry.start_calls) == 1
        call = engine_registry.start_calls[0]
        assert call["node_http"] == "ws://localhost:8546"
        assert call["node_ws"] == "ws://localhost:8546"
        # verify_state_view is the V4 state view constant (non-empty)
        assert call["verify_state_view"].startswith("0x")

        # dispatcher seeded at the fetched current_block
        assert runner.session.dispatcher is not None
        assert runner.session.dispatcher.current_block == 12_345

        # CRITICAL invariant: start() does NOT resume the pump
        assert engine_registry.engine.resumed is False

    async def test_start_advances_current_block_when_backfill_ahead(self) -> None:
        engine_registry = FakeEngineRegistry(backfill_target=13_000)  # ahead of latest 12_345
        runner = _runner(engine_registry=engine_registry)

        await runner.start()

        assert runner.session.dispatcher is not None
        assert runner.session.dispatcher.current_block == 13_000


class TestBotRunnerRun:
    async def test_run_enforces_phase_ordering(self) -> None:
        events: list[str] = []
        bot = FakeBot(events=events)
        engine_registry = FakeEngineRegistry(backfill_target=12_000, events=events)

        runner = _runner(
            bot=bot,
            engine_registry=engine_registry,
            path_builder=_Recorder(events, "path_builder"),
            consumer=_Recorder(events, "consumer"),
        )
        await runner.start()
        events.clear()  # only observe run()'s sequence

        await runner.run()

        # The engine's start flow first (the facets enable, then the consumer's
        # resume arms the pump, then the hosted I/O), then the drain task, then
        # registration, then the trim it completes.
        assert events == [
            "enable_facets",
            "start_hosted_session",
            "consumer",
            "path_builder",
            "release",
        ]
        assert engine_registry.engine.resumed is True
        assert bot.released is True

    async def test_run_drops_bot_before_main_loop(self) -> None:
        bot = FakeBot()
        engine_registry = FakeEngineRegistry()
        session = session_for_test(bot=bot, engine_registry=engine_registry)

        await session.run()

        # bot released + dropped; engine_registry survives (holds its own Bot ref)
        assert bot.released is True
        assert session.actors is not None
        assert session.actors.bot is None
        assert session.actors.engine_registry is engine_registry

    async def test_exit_cancels_consumer_when_run_raises(self) -> None:
        bot = FakeBot()

        # a hanging consumer (pending forever) + a path_builder that raises
        async def hanging_consumer(*args: Any, **kwargs: Any) -> None:
            await asyncio.Event().wait()

        async def raising_path_builder(**kwargs: Any) -> None:
            await asyncio.sleep(0)  # yield: stands in for the builder's first await
            boom = "build_paths failed"
            raise RuntimeError(boom)

        session = session_for_test(
            bot=bot,
            path_builder=raising_path_builder,
            consumer=hanging_consumer,
        )

        boom = "build_paths failed"
        with pytest.raises(RuntimeError, match=boom):
            async with session:
                await session.run()

        # the consumer task must have been cancelled by the exit teardown
        consumer_task = session.session_watch.consumer_task
        assert consumer_task is not None
        assert consumer_task.cancelled()

    async def test_teardown_leaves_no_pending_tasks_or_unawaited_coroutines(self) -> None:
        """The one-owner teardown is complete: every session task is reaped by
        the context-manager exit, and nothing leaks a pending task or an
        unawaited coroutine."""

        async def forever_path_builder(**kwargs: Any) -> None:
            await asyncio.Event().wait()  # never completes on its own

        session = session_for_test(
            path_builder=forever_path_builder,
            scheduler=asyncio.create_task,
        )

        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            async with session:
                await session.run()
            gc.collect()

        leaked = [task for task in asyncio.all_tasks() if task is not asyncio.current_task()]
        assert leaked == []
        assert [warning for warning in caught if "never awaited" in str(warning.message)] == []


class TestSessionPhaseMachine:
    """The session lifecycle is a typed FSM: ``New -> Started -> Running ->
    Closed``. Legality is delegated to the Rust host's ``SessionPhase`` table
    (``strategy_host.rs``, read through ``degenbot._ffi.session_phase_next``) —
    the Python enum translates the host's verdict into :class:`PhaseError` and
    never authors the matrix. These tests pin the delegated verdicts so a
    host-table change surfaces as a loud test failure, not silent drift.
    """

    async def test_happy_path_phase_progression(self) -> None:
        runner = _runner()
        assert runner.session.phase is SessionPhase.NEW

        await runner.start()
        assert runner.session.phase is SessionPhase.STARTED

        await runner.run()
        assert runner.session.phase is SessionPhase.RUNNING

        await runner.shutdown()
        assert runner.session.phase is SessionPhase.CLOSED

    async def test_run_before_start_refused(self) -> None:
        session = Session(offline_cfg())
        with pytest.raises(PhaseError, match="requires phase 'started'"):
            await session.run()
        # The refusal leaves the phase untouched and no actor resolved.
        assert session.phase is SessionPhase.NEW
        assert session.actors is None

    async def test_start_from_running_refused(self) -> None:
        session = session_for_test()
        await session.run()

        with pytest.raises(PhaseError, match="running"):
            await session.start()
        assert session.phase is SessionPhase.RUNNING

    async def test_start_from_closed_refused(self) -> None:
        session = session_for_test()
        await session.shutdown()

        with pytest.raises(PhaseError, match="closed"):
            await session.start()
        assert session.phase is SessionPhase.CLOSED

    async def test_query_before_running_refused(self) -> None:
        session = session_for_test()
        with pytest.raises(PhaseError, match="needs 'running'"):
            await session.enqueue_path([])
        with pytest.raises(PhaseError, match="needs 'running'"):
            await session.trigger_discovery()
        assert session.phase is SessionPhase.STARTED

    async def test_shutdown_legal_from_every_phase(self) -> None:
        # The SIGINT teardown ordering depends on shutdown() being reachable
        # at any lifecycle point; the host table admits it everywhere.
        fresh = Session(offline_cfg())
        await fresh.shutdown()
        assert fresh.phase is SessionPhase.CLOSED

        started = session_for_test()
        await started.shutdown()
        assert started.phase is SessionPhase.CLOSED

        running = session_for_test()
        await running.run()
        await running.shutdown()
        assert running.phase is SessionPhase.CLOSED

    async def test_start_started_reentry_is_noop(self) -> None:
        # Started re-entry is the deliberate idempotent no-op (Running/
        # Closed re-entry raises — pinned above).
        runner = _runner()
        first = await runner.start()
        registry = runner.session.actors.engine_registry  # type: ignore[union-attr]

        second = await runner.start()

        assert first is second is runner
        assert len(registry.start_calls) == 1

    def test_phase_table_mirrors_the_host_matrix(self) -> None:
        # The full 4x4 delegated matrix (phase x operation), pinned directly
        # against the Python enum's translation of the host verdicts.
        assert SessionPhase.NEW.on_start() is SessionPhase.STARTED
        assert SessionPhase.STARTED.on_start() is SessionPhase.STARTED
        for phase in (SessionPhase.RUNNING, SessionPhase.CLOSED):
            with pytest.raises(PhaseError, match="session can only start from New"):
                phase.on_start()

        assert SessionPhase.STARTED.on_run() is SessionPhase.RUNNING
        for phase in (SessionPhase.NEW, SessionPhase.RUNNING, SessionPhase.CLOSED):
            with pytest.raises(PhaseError, match="requires phase 'started'"):
                phase.on_run()

        assert SessionPhase.RUNNING.on_query("enqueue_path") is SessionPhase.RUNNING
        for phase in (SessionPhase.NEW, SessionPhase.STARTED, SessionPhase.CLOSED):
            with pytest.raises(PhaseError, match="needs 'running'"):
                phase.on_query("enqueue_path")

        # shutdown is total: every phase moves to Closed.
        for phase in (
            SessionPhase.NEW,
            SessionPhase.STARTED,
            SessionPhase.RUNNING,
            SessionPhase.CLOSED,
        ):
            assert phase.on_shutdown() is SessionPhase.CLOSED


class TestOneConsumerPerSession:
    """The engine's event stream is claimed ONCE: one session, one consumer.

    One session has one consumer: the engine's event hand-off (``EventHandoff``)
    moves into the session consumer together with the claim its ``resume``
    consumes. A second consumer cannot attach, and the refusal names the reason
    instead of aliasing the one consume loop.
    """

    def test_a_second_consumer_attach_is_refused(self) -> None:
        engine = ArbitrageEngine()
        executor = offline_executor(Dispatcher.for_block(12_345))
        SessionConsumer(executor, allow_quiet_end=True).attach(engine)

        with pytest.raises(RuntimeError, match="already claimed"):
            SessionConsumer(executor, allow_quiet_end=True).attach(engine)


class TestShutdown:
    """``shutdown()`` is the clean-shutdown seam that hands a Ctrl-C to the Rust
    core before the process exits.

    The pump task runs on the shared tokio runtime (decoupled from the asyncio
    loop), so a ``KeyboardInterrupt`` tearing down ``asyncio.run`` does not reach
    it — the pump keeps blocking on the WS stream, holding process exit for up
    to 60s on a silent subscription. ``shutdown()`` closes that gap by calling
    ``engine.close()`` (which sets the shutdown flag + aborts the pump task). It
    must be best-effort: callable at any lifecycle point, swallow any error from
    a torn-down engine, and idempotent (so both the exit teardown and a signal
    handler can call it).
    """

    async def test_shutdown_calls_engine_stop_once(self) -> None:
        engine_registry = FakeEngineRegistry()
        session = session_for_test(engine_registry=engine_registry)

        await session.shutdown()

        assert engine_registry.engine.stop_calls == 1, (
            "shutdown() must call engine.close() exactly once"
        )

    async def test_shutdown_is_idempotent(self) -> None:
        # Mirrors the Rust stop() contract: the second call must be a no-op
        # (the handle is taken/cleared on the first), not an error. This
        # matters because the teardown calls shutdown() and a KeyboardInterrupt
        # handler might too.
        engine_registry = FakeEngineRegistry()
        session = session_for_test(engine_registry=engine_registry)

        await session.shutdown()
        await session.shutdown()

        assert engine_registry.engine.stop_calls == 2, (
            "shutdown() is a thin delegate — idempotence is the Rust contract"
        )

    async def test_shutdown_swallows_engine_stop_exception(self) -> None:
        # A partial-startup teardown (engine torn down mid-lifecycle) must not
        # let engine.close() mask the original in-flight exception. shutdown()
        # swallows + logs any error from stop().
        engine_registry = FakeEngineRegistry()
        engine_registry.engine.stop_raises = RuntimeError("engine torn down")
        session = session_for_test(engine_registry=engine_registry)

        # Must NOT raise — the whole point of the best-effort contract.
        await session.shutdown()

        assert engine_registry.engine.stop_calls == 1, (
            "stop() was still invoked (the raise was after the call counted)"
        )

    async def test_shutdown_noop_before_start(self) -> None:
        # Callable at any lifecycle point — before start() ran, no actors exist,
        # so shutdown() is a quiet no-op (no AttributeError). Let a Ctrl-C
        # during startup still exit cleanly.
        session = Session(offline_cfg())

        await session.shutdown()  # must not raise
        assert session.phase is SessionPhase.CLOSED

    async def test_exit_calls_shutdown_before_cancelling_consumer(self) -> None:
        # The ordering invariant: stop() the pump FIRST, then cancel the
        # consumer. Stopping the pump closes the channels -> the consumer's
        # next __anext__ raises StopAsyncIteration -> it ends without needing
        # the CancelledError path. Assert the call order via the event list
        # FakeEngine/FakeBot append to.
        events: list[str] = []
        bot = FakeBot(events=events)
        engine_registry = FakeEngineRegistry(events=events)

        async def hanging_consumer(*args: Any, **kwargs: Any) -> None:
            await asyncio.Event().wait()

        session = session_for_test(
            bot=bot,
            engine_registry=engine_registry,
            consumer=hanging_consumer,
        )

        async with session:
            # No run() call: the exit teardown must work from the started-only
            # state (shutdown() + consumer-task cancel are no-op-safe there).
            pass

        assert engine_registry.engine.stop_calls == 1
        assert "close" in events

    async def test_close_stops_the_pump_before_cancelling_the_consumer(self) -> None:
        """The ordering edge with a LIVE consumer: the pump stop (the engine
        close) lands before the consumer observes its cancellation.

        A raising detection future ends the main loop before the watch's
        retrieval can run, so the consumer is still pending when close() tears
        the session down — exactly the window the ordering protects.
        """

        events: list[str] = []

        class _RaisingDetectionEngine(FakeEngine):
            async def session_end_future(self) -> str:
                msg = "pump channel dropped"
                raise RuntimeError(msg)

        engine_registry = FakeEngineRegistry(
            engine=_RaisingDetectionEngine(events=events),
            events=events,
        )

        async def hanging_consumer(*args: Any, **kwargs: Any) -> None:
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                events.append("consumer-cancelled")
                raise

        session = session_for_test(
            engine_registry=engine_registry,
            consumer=hanging_consumer,
        )

        with pytest.raises(RuntimeError, match="pump channel dropped"):
            async with session:
                await session.run()

        assert events.index("close") < events.index("consumer-cancelled")


class TestSigintHandler:
    """The SIGINT->``engine.close()`` handler closes the "first Ctrl-C swallowed"
    gap.

    During ``build_paths`` the main thread is blocked inside the synchronous
    ``find_paths`` graph prep / the Rust ``find_paths_rust`` DFS. Python's
    default SIGINT -> ``KeyboardInterrupt`` is deferred until that section
    yields to the eval loop, so the first Ctrl-C appeared swallowed: the pump
    (on the shared tokio runtime) kept running and the operator pressed again.
    ``start()`` binds a handler that calls ``engine.close()`` *immediately* the
    moment the signal arrives (the Rust DFS releases the GIL, so the handler
    runs mid-DFS). These tests verify the binding lifecycle without sending a
    real SIGINT (which is unsafe in a pytest worker).
    """

    async def test_install_binds_custom_handler_after_start(self) -> None:
        prev = signal.getsignal(signal.SIGINT)
        runner = _runner(install_sigint=True)

        await runner.start()

        bound = signal.getsignal(signal.SIGINT)
        assert bound is not prev, "start() must bind the custom SIGINT handler"
        assert bound != signal.SIG_DFL, "custom handler must replace the default"
        await runner.shutdown()

    async def test_exit_restores_previous_handler(self) -> None:
        baseline = signal.getsignal(signal.SIGINT)
        runner = _runner(install_sigint=True)
        await runner.start()
        assert signal.getsignal(signal.SIGINT) is not baseline

        async with runner:
            pass

        # The teardown restored the previous handler (whatever it was —
        # typically asyncio.run's Runner handler, not SIG_DFL).
        assert signal.getsignal(signal.SIGINT) is baseline, (
            "the teardown must restore the SIGINT handler to the pre-start value"
        )

    async def test_install_sigint_false_does_not_bind(self) -> None:
        baseline = signal.getsignal(signal.SIGINT)
        runner = _runner(install_sigint=False)

        await runner.start()

        # Handler untouched — tests use this to avoid process-global pollution.
        assert signal.getsignal(signal.SIGINT) is baseline, (
            "install_sigint=False must not bind a handler"
        )
        await runner.shutdown()

    async def test_handler_closure_calls_engine_stop(self) -> None:
        # The bound handler, when invoked, must call engine.close() so the pump
        # is killed the instant SIGINT arrives — not deferred until find_paths
        # yields. We invoke the handler directly (not via OS signal, which is
        # unsafe under pytest) — same callable Python would call.
        engine_registry = FakeEngineRegistry()
        session = session_for_test(engine_registry=engine_registry, install_sigint=True)

        handler = signal.getsignal(signal.SIGINT)
        assert handler is not signal.SIG_DFL

        # Invoking the handler must stop the engine. It also re-raises
        # KeyboardInterrupt (mirroring the default handler) — that's the
        # mechanism by which `await session.run()` unwinds to the teardown.
        with pytest.raises(KeyboardInterrupt):
            handler(signal.SIGINT, None)  # type: ignore[operator]

        assert engine_registry.engine.stop_calls == 1, (
            "the SIGINT handler must call engine.close() so the pump dies "
            "immediately, even while the main thread is blocked in find_paths"
        )
        await session.shutdown()

    async def test_the_teardown_restores_the_handler_once(self) -> None:
        baseline = signal.getsignal(signal.SIGINT)
        runner = _runner(install_sigint=True)
        await runner.start()
        assert signal.getsignal(signal.SIGINT) is not baseline

        await runner.session.close()
        assert signal.getsignal(signal.SIGINT) is baseline

        await runner.session.close()
        assert signal.getsignal(signal.SIGINT) is baseline, (
            "a second teardown restores nothing (the handler is already unbound)"
        )


class TestConstructionContext:
    """Sub-A seam: ``ConstructionContext`` bundles the registration-owned
    construction resources (Rust-build Bot entry + a database path + chain_id +
    WETH) so a background registration task owns them out of the main-loop
    trim."""

    async def test_run_passes_context_only_for_real_build_paths(self) -> None:
        """With an injected (fake) path_builder, run() must NOT build a
        context (fakes lack the builder surface) and passes context=None."""
        engine_registry = FakeEngineRegistry()
        seen: dict[str, Any] = {}

        async def recording_path_builder(**kwargs: Any) -> None:
            await asyncio.sleep(
                0
            )  # single yield: stands in for the real builder's first await (RPC verify)
            seen["kwargs"] = dict(kwargs)

        session = session_for_test(
            engine_registry=engine_registry,
            path_builder=recording_path_builder,
        )
        await session.start()
        await session.run()

        # Injected builder => run() must NOT construct a context, and must pass
        # context=None to the injected builder.
        assert session.registration_context is None
        assert "options" in seen["kwargs"]
        assert seen["kwargs"]["options"].context is None
        # The builder still receives the other construction kwargs.
        assert seen["kwargs"]["engine_registry"] is engine_registry


class TestSubBBackgroundRegistration:
    """Sub-B: run() decouples discovery from the main loop — production spawns
    the registration pipeline as a background task with a cross-task fail-fast
    channel, and the state-trim runs on registration completion (not on the
    main-loop entry path)."""

    async def test_background_fatal_verification_fail_fast(self) -> None:
        """A fatal verification error in the background registration cancels the
        main-loop consumer and re-raises loudly (never silently swallowed)."""

        async def hanging_consumer(*args: Any, **kwargs: Any) -> None:
            # Main loop that never completes on its own — only cancellation
            # (from the fail-fast channel) can end it.
            await asyncio.Event().wait()

        async def raising_path_builder(**kwargs: Any) -> None:
            await asyncio.sleep(
                0
            )  # single yield: stands in for the real builder's pre-failure await
            boom = "tick data mismatch"
            raise VerificationMismatchError(boom)

        session = session_for_test(
            path_builder=raising_path_builder,
            consumer=hanging_consumer,
        )
        with pytest.raises(VerificationMismatchError, match="tick data mismatch"):
            await session.run()

        # The watch cancelled the main-loop consumer so the session can't keep
        # trading on unverified state.
        consumer_task = session.session_watch.consumer_task
        assert consumer_task is not None
        assert consumer_task.cancelled()

    async def test_background_run_trims_after_completion(self) -> None:
        """The state-trim runs after the background registration completes, not
        on the main-loop entry path (so it cannot clobber the shared registries
        the still-running registration reads)."""
        bot = FakeBot()
        engine_registry = FakeEngineRegistry()
        session = session_for_test(bot=bot, engine_registry=engine_registry)

        calls: list[Any] = []

        async def recording_path_builder(**kwargs: Any) -> None:
            await asyncio.sleep(
                0
            )  # single yield: stands in for the real builder's first await (RPC verify)
            calls.append(kwargs["options"].context)

        await RunRitual(session)._run_registration_background(
            path_builder=recording_path_builder,
            registration_context=None,
            retry_policy=None,
        )

        # Builder ran, then the trim executed (bot released + dropped).
        assert calls == [None]
        assert bot.released is True
        assert session.actors is not None
        assert session.actors.bot is None

    async def test_trim_refused_while_registration_climbs(self) -> None:
        """An outside caller may not trim while the background registration is
        live and still climbing — the registration's ConstructionContext holds
        the same registries the trim clears, and the refusal is side-effect free."""
        bot = FakeBot()
        started = asyncio.Event()
        climb = asyncio.Event()

        async def blocking_path_builder(**kwargs: Any) -> None:
            started.set()
            await climb.wait()

        async def hanging_consumer(*args: Any, **kwargs: Any) -> None:
            await asyncio.Event().wait()

        session = session_for_test(
            bot=bot,
            path_builder=blocking_path_builder,
            consumer=hanging_consumer,
            # The hand-off parks on a real await, so drive the production
            # scheduler (the deterministic double refuses a suspending hand-off).
            scheduler=asyncio.create_task,
        )
        run_task = asyncio.create_task(session.run())
        try:
            # Deadlock guard only — not an ordering assertion: `started` is the
            # fake builder's own edge. The budget only turns "the registration
            # never climbed" into a named failure.
            await asyncio.wait_for(started.wait(), timeout=DEADLOCK_GUARD_S)
            registration_task = session.session_watch.registration_task
            assert registration_task is not None
            assert not registration_task.done()

            with pytest.raises(RuntimeError, match="still climbing"):
                session.trim_python_state()

            # Refused before any mutation: nothing released, bot ref intact.
            assert bot.released is False
            assert session.actors is not None
            assert session.actors.bot is bot
        finally:
            run_task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await run_task

    async def test_background_completion_closes_snapshot_tx(self) -> None:
        """A *healthy* (non-cancelled) registration must still close the
        snapshot read-tx after `build_paths` completes — the canary stays
        active in the normal path (WAL reclamation preserved)."""
        calls: list[str] = []
        # `RecordingPyBot` records `close_snapshot_tx` on the shared event list.
        bot = FakeBot(events=calls, py_bot=RecordingPyBot(calls))
        session = session_for_test(bot=bot)

        async def noop_path_builder(**kwargs: Any) -> None:
            await asyncio.sleep(
                0
            )  # single yield: stands in for the real builder's construction await

        await RunRitual(session)._run_registration_background(
            path_builder=noop_path_builder,
            registration_context=None,
            retry_policy=None,
        )

        # The successful run commits the read tx (canary fires) + releases the bot.
        assert calls.count("close_snapshot_tx") == 1
        assert bot.released is True
        assert session.actors is not None
        assert session.actors.bot is None

    async def test_background_cancel_closes_snapshot_tx_after_the_assemblers(self) -> None:
        """A mid-registration cancel closes the read-tx AFTER the assemblies release.

        Registration's `assemble_*_tick_map` calls each hold a handle on the
        retained snapshot read tx. Cancelling the registration unwinds the
        builder FIRST — its `finally` releases that handle — and only then does
        the trim reach `close_snapshot_tx`. The double's canary refuses while any
        assembler still holds a handle, so passing it IS the invariant: the
        commit ran with a sole holder, and CancelledError propagated unadorned.

        The residual holders live deeper (inside the engine's crawl units), where
        the core guard's own drain waits them out; the edge asserted here is the
        one the ritual owns — the builder is unwound before the trim.
        """
        calls: list[str] = []
        py_bot = RecordingPyBot(calls)
        bot = FakeBot(events=calls, py_bot=py_bot)
        session = session_for_test(bot=bot)

        builder_started = asyncio.Event()

        async def hanging_path_builder(**kwargs: Any) -> None:
            # One in-flight tick-map assembly, held for the builder's lifetime.
            py_bot.acquire_tick_map_handle()
            builder_started.set()
            try:
                await asyncio.Event().wait()
            finally:
                py_bot.release_tick_map_handle()

        task = asyncio.create_task(
            RunRitual(session)._run_registration_background(
                path_builder=hanging_path_builder,
                registration_context=None,
                retry_policy=None,
            )
        )
        # Deadlock guard only — not an ordering assertion: the fake builder sets
        # `builder_started` before parking, and the cancel below is what the
        # test asserts on.
        await asyncio.wait_for(builder_started.wait(), timeout=DEADLOCK_GUARD_S)
        task.cancel()
        # CancelledError propagates cleanly — the close must not raise in its place.
        with pytest.raises(asyncio.CancelledError):
            await task

        # The invariant, as an ordering edge: the assembler released its handle
        # before the canary ran, and nothing was left in flight.
        assert "close_snapshot_tx" in calls, "the cancel branch runs the same trim"
        assert calls.index("assembler_released") < calls.index("close_snapshot_tx"), (
            "the snapshot read-tx must close only after the assemblies released"
        )
        assert py_bot.in_flight == 0
        assert bot.released is True


class TestSubCBgRegistrationConcurrency:
    """Sub-C: the background-registration orchestration must never deadlock or
    starve the main loop / dispatch, and the fail-fast channel must deliver a
    fatal registration error exactly once.

    Scoping note (consistent with Sub-A/Sub-B): registration runs as an asyncio
    task cooperatively interleaved with the consumer (the pump itself solves on
    its own tokio thread, independent of this loop). These tests drive the
    asyncio-facing orchestration with controllable fakes — forever-discovery,
    draining RPC-verify awaits, a growing block stream, and a fatal registration
    error — and assert the hot loop keeps progressing throughout."""

    async def test_forever_registration_does_not_stall_main_loop(self) -> None:
        """Discovery that never exhausts must not stall the main loop: the
        consumer makes full progress while registration still climbs."""
        dispatch_work: list[int] = []
        climbed = -1

        async def forever_path_builder(**kwargs: Any) -> None:
            nonlocal climbed
            i = 0
            while True:  # discovery never exhausts, but yields cooperatively
                climbed = i
                i += 1
                await asyncio.sleep(
                    0
                )  # yield stands in for the real builder's per-path construction await

        async def consumer(*args: Any, **kwargs: Any) -> dict[str, Any]:
            # dispatch path — discrete work, then end the main loop
            for n in range(25):
                dispatch_work.append(n)
                await asyncio.sleep(0)  # yield stands in for one dispatch hot-loop await
            return {"batches": 0, "end": "quiet-end"}

        session = session_for_test(
            path_builder=forever_path_builder,
            consumer=consumer,
            # A builder that never returns needs the production scheduler.
            scheduler=asyncio.create_task,
        )
        await session.run()

        # The hot loop made FULL progress while registration climbed forever —
        # discovery never blocked main-loop/dispatch work.
        assert dispatch_work == list(range(25))
        assert climbed > 0, "registration must have actually climbed"
        # run()'s finally cancelled the still-climbing registration at teardown.
        reg = session.session_watch.registration_task
        assert reg is not None
        assert reg.cancelled()

    async def test_background_rpc_verify_drain_completes_without_deadlock(self) -> None:
        """A registration task draining many RPC-verify awaits and the consumer
        both complete cleanly — cooperative scheduling never deadlocks."""
        verify_steps = 0
        dispatch_work: list[int] = []

        async def draining_path_builder(**kwargs: Any) -> None:
            nonlocal verify_steps
            for _ in range(40):  # RPC-verify awaits (each a cooperative yield)
                verify_steps += 1
                await asyncio.sleep(0)  # each yield stands in for one RPC-verify await

        async def consumer(*args: Any, **kwargs: Any) -> dict[str, Any]:
            # The hot loop does not depend on a 'final' discovery state: advance
            # dispatch while registration drains, then finish with it complete.
            for n in range(10):
                dispatch_work.append(n)
                await asyncio.sleep(0)  # yield stands in for one dispatch hot-loop await
            registration_task = session.session_watch.registration_task
            assert registration_task is not None
            await registration_task  # returns once the drain is done
            return {"batches": 0, "end": "quiet-end"}

        session = session_for_test(path_builder=draining_path_builder, consumer=consumer)
        await session.run()

        assert verify_steps == 40, "registration must have drained all verifies"

        assert dispatch_work == list(range(10))
        reg = session.session_watch.registration_task
        # Clean, deadlock-free completion: registration finished without error.
        assert reg is not None
        assert reg.done()
        assert reg.exception() is None

    async def test_fail_fast_delivered_exactly_once(self) -> None:
        """A fatal registration transport error cancels the main loop and is
        delivered exactly once through the cross-task fail-fast channel — never
        swallowed, never re-raised twice."""

        async def hanging_consumer(*args: Any, **kwargs: Any) -> None:
            await asyncio.Event().wait()

        async def raising_path_builder(**kwargs: Any) -> None:
            await asyncio.sleep(
                0
            )  # single yield: stands in for the real builder's pre-failure await
            boom = "provider transport failure after bounded retry"
            raise VerificationRpcError(boom)

        session = session_for_test(
            path_builder=raising_path_builder,
            consumer=hanging_consumer,
        )
        with pytest.raises(VerificationRpcError, match="provider transport"):
            await session.run()

        # The watch cancelled the hot loop and the fatal was surfaced exactly
        # once (retrieved from the task, not re-raised twice).
        consumer_task = session.session_watch.consumer_task
        assert consumer_task is not None
        assert consumer_task.cancelled()
        reg = session.session_watch.registration_task
        assert reg is not None
        assert reg.done()
        assert isinstance(reg.exception(), VerificationRpcError)

    async def test_registration_climbs_concurrently_with_main_loop(self) -> None:
        """Background discovery registration keeps climbing in its own task
        while the main loop runs."""
        climbed = -1

        async def forever_path_builder(**kwargs: Any) -> None:
            nonlocal climbed
            i = 0
            while True:
                climbed = i
                i += 1
                await asyncio.sleep(
                    0
                )  # yield stands in for the real builder's per-path construction await

        async def recording_consumer(loop: object, consumer: object) -> dict[str, Any]:
            for _ in range(3):
                await asyncio.sleep(0)  # yield stands in for the drain's per-batch render await
            return {"batches": 0, "end": "quiet-end"}

        session = session_for_test(
            path_builder=forever_path_builder,
            consumer=recording_consumer,
            # A builder that never returns needs the production scheduler.
            scheduler=asyncio.create_task,
        )
        await session.run()

        assert session.actors is not None
        assert session.actors.engine_registry.engine.resumed is True
        assert climbed > 0, "registration must have climbed concurrently with the main loop"
        # Main loop ended (the drain adapter returned); run()'s finally
        # cancelled the still-climbing registration.
        registration_task = session.session_watch.registration_task
        assert registration_task is not None
        assert registration_task.cancelled()


class TestOngoingDiscovery:
    """The run()-level wiring when discovery never "completes".

    The unbounded production discovery producer (``_discovery_producer_forever``
    re-sweeping the subgraph) was stripped back to a single discovery pass, so
    the producer-level tests are gone. What remains is the run()-level
    guarantee: with a never-returning injected path builder there is no
    "registration completion", so the Sub-B state-trim runs when the run cancels
    the background task at shutdown — still exactly once and not mid-climb."""

    async def test_forever_discovery_trims_state_on_shutdown(self) -> None:
        """With forever (never-returning) discovery there is no "registration
        completion", so the state-trim runs when the run cancels the background
        task at shutdown instead — still exactly once and not mid-climb."""
        bot = FakeBot()

        async def forever_path_builder(**kwargs: Any) -> None:
            await asyncio.Event().wait()  # never completes on its own

        async def consumer(*args: Any, **kwargs: Any) -> dict[str, Any]:
            for _ in range(3):
                await asyncio.sleep(0)  # each yield stands in for one hot-loop await
            return {"batches": 0, "end": "quiet-end"}

        session = session_for_test(
            bot=bot,
            path_builder=forever_path_builder,
            consumer=consumer,
            # A builder that never returns needs the production scheduler: the
            # deterministic double only drives hand-offs that finish inline.
            scheduler=asyncio.create_task,
        )
        await session.run()

        # Main loop ended (finite consumer) -> run()'s finally cancelled the
        # forever registration -> trim ran on cancellation (shutdown-time).
        assert bot.released is True
        reg = session.session_watch.registration_task
        assert reg is not None
        assert reg.cancelled()


class _ScriptedReceipt:
    """Receipt double (PRG-5): the unit runs to completion AT SUBMISSION
    (the seat-equivalent for a test double), storing the outcome — done()
    flips like a receipt parked on a seat, result() re-raises the failure,
    wait_async() delivers the stored outcome."""

    def __init__(self, work: object) -> None:
        self._value: object | None = None
        self._error: Exception | None = None
        try:
            self._value = work()  # type: ignore[operator]
        except Exception as exc:  # ruff: ignore[blind-except] the seat
            # re-raises the callable's exact failure through receipt.result()
            self._error = exc

    async def wait_async(self) -> None:
        pass

    def result(self) -> object:
        if self._error is not None:
            raise self._error
        return self._value

    def done(self) -> bool:
        return True


@dataclass(frozen=True)
class _PoolHandle:
    """The Rust pool-handle slice the engine reads: the pool id."""

    pool_id: int


class TestSessionOperatorSurface:
    """The programmatic add-a-path-at-any-time surface exposed on the session
    (``enqueue_path`` / ``trigger_discovery``), which routes into the long-lived
    engine crawl session parked on the registration context. A fake run boots no
    crawl, so the surface must refuse loudly; the trim-proof routing is covered
    by ``tests/arbitrage/test_crawl_session.py``."""

    async def test_programmatic_surface_raises_without_live_crawl(self) -> None:
        """With an injected (fake) run no crawl was booted — the operator
        surface must raise loudly, never fail silently or touch a None."""
        session = session_for_test()

        await session.run()

        # A fake run parks no construction context, so no crawl session.
        assert session.registration_context is None
        with pytest.raises(RuntimeError, match="no live crawl session"):
            await session.enqueue_path([])
        with pytest.raises(RuntimeError, match="no live crawl session"):
            await session.trigger_discovery()

    async def test_mid_run_add_path_does_not_stall_dispatch(self) -> None:
        """Adding a path mid-run via the programmatic surface does not stall or
        abort the pump: the consumer keeps dispatching prior work while the
        operator add is routed to the live crawl session."""
        dispatch_work: list[int] = []
        added: list[tuple[object, object]] = []

        class _FakePipeline:
            def __init__(self) -> None:
                self.enqueue_calls = 0
                self.trigger_calls = 0

            async def enqueue_path(self, path_steps, directions=None):
                self.enqueue_calls += 1
                added.append((path_steps, directions))

            async def trigger_discovery(self, bound=None):
                self.trigger_calls += 1
                return int(bound or 0)

        fake_pipeline = _FakePipeline()

        async def consumer(*args: Any, **kwargs: Any) -> dict[str, Any]:
            for n in range(20):
                dispatch_work.append(n)
                if n == 7:
                    # The real run parks the booted crawl on the construction
                    # context; this fake run boots none, so park the double the
                    # same way ``build_paths`` does before the operator asks.
                    session.registration_context = ConstructionContext(
                        bot=None,  # type: ignore[arg-type]
                        chain_id=1,
                        database_path=None,  # type: ignore[arg-type]
                        construction_route=None,  # type: ignore[arg-type]
                        session=fake_pipeline,
                    )
                    # Operator adds a path + triggers discovery mid-run while
                    # the hot loop keeps solving previously-added hops.
                    await session.enqueue_path(["hop-a", "hop-b"], directions=[True, False])
                    await session.trigger_discovery(bound=3)
                await asyncio.sleep(0)  # yield stands in for one dispatch hot-loop await
            return {"batches": 0, "end": "quiet-end"}

        session = session_for_test(consumer=consumer)
        await session.run()

        # Full dispatch progress despite the mid-run add — no stall, no abort.
        assert dispatch_work == list(range(20))
        assert fake_pipeline.enqueue_calls == 1
        assert fake_pipeline.trigger_calls == 1
        assert added == [(["hop-a", "hop-b"], [True, False])]


class TestPumpFinishedWatchdog:
    """Pump watchdog: when the Rust pump task finishes OUTSIDE ``stop()``
    (hotpath timed exit / WS stream end / panic), the session must notice and
    tear down — surfacing the loud session-end abort, never idling forever on
    a dead engine.

    The watchdog awaits the engine's real completion future — no poll, no
    injected-engine bypass. Test doubles satisfy the same awaitable contract:
    ``FakeEngine.session_end_future`` never resolves (a live fake pump), while a
    finishing/panicking engine resolves it.
    """

    async def test_pump_finished_outside_stop_surfaces_the_session_end_abort(self) -> None:
        engine_registry = FakeEngineRegistry()

        class _FinishingEngine(FakeEngine):
            def __init__(self) -> None:
                super().__init__()
                self.pump_ended = asyncio.Event()
                self.watchdog_parked = asyncio.Event()

            async def session_end_future(self) -> str:
                # The watchdog awaiting this future IS the readiness signal.
                self.watchdog_parked.set()
                await self.pump_ended.wait()
                return "PumpFinished"

        finishing = _FinishingEngine()
        engine_registry.engine = finishing

        consumer_exited = asyncio.Event()

        async def hanging_consumer(*args: Any, **kwargs: Any) -> None:
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                consumer_exited.set()
                raise

        session = session_for_test(
            engine_registry=engine_registry,
            consumer=hanging_consumer,
        )

        async def _end_pump_soon() -> None:
            # Fire only once run()'s watchdog is parked on the pump-end future.
            await finishing.watchdog_parked.wait()
            finishing.pump_ended.set()

        fire = asyncio.create_task(_end_pump_soon())
        try:
            # run() must surface the loud session-end abort (and never hang)
            # once the watchdog fires.
            with pytest.raises(RuntimeError, match="PumpFinished"):
                async with session:
                    await session.run()
        finally:
            fire.cancel()

        assert consumer_exited.is_set(), "the watch must cancel the idling consumer"

    async def test_pump_panic_completion_cancels_consumer_exactly_once(self) -> None:
        # A panicked pump drops its completion sender, so the future resolves
        # (never hangs). The watch then cancels the idling consumer exactly once.
        engine_registry = FakeEngineRegistry()

        class _PanickedEngine(FakeEngine):
            async def session_end_future(self) -> str:
                # A panicked pump task drops its completion sender; a real
                # awaitable resolves after a beat (it does not raise). These
                # yields stand in for that pending window before resolution.
                for _ in range(3):
                    await asyncio.sleep(0)
                return "PumpFinished"

        engine_registry.engine = _PanickedEngine()

        cancel_count = 0
        consumer_exited = asyncio.Event()

        async def hanging_consumer(*args: Any, **kwargs: Any) -> None:
            nonlocal cancel_count
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                cancel_count += 1
                consumer_exited.set()
                raise

        session = session_for_test(
            engine_registry=engine_registry,
            consumer=hanging_consumer,
        )
        with pytest.raises(RuntimeError, match="PumpFinished"):
            async with session:
                await session.run()

        assert consumer_exited.is_set(), "the watch must cancel the idling consumer"
        assert cancel_count == 1, "the consumer is cancelled exactly once"

    async def test_watchdog_parks_while_pump_is_live_and_resolves_at_pump_finish(self) -> None:
        # Injected engines satisfy the real awaitable contract: a completion
        # future the fake pump owns as a gate. The test drives both sides of
        # the ordering: parked while the gate is closed, resolved once it
        # opens — turn boundaries, not a wall-clock window.
        fake_engine = FakeEngine()

        async def hanging_consumer(*args: Any, **kwargs: Any) -> None:
            await asyncio.Event().wait()

        session = session_for_test(
            engine_registry=FakeEngineRegistry(engine=fake_engine),
            consumer=hanging_consumer,
        )
        async with session:
            watchdog = asyncio.create_task(session.pump_finished_watchdog())
            try:
                # Gate closed (pump live): the completion surface cannot
                # resolve. Two yields let the watchdog reach its session-end
                # await; the parked assertion is then ordering, not a duration.
                await asyncio.sleep(0)  # yield: start the watchdog task
                await asyncio.sleep(0)  # yield: reach the session-end await
                assert not watchdog.done(), "a live pump must park the watchdog"

                # The pump finishes: the gate opens, so the watchdog's
                # completion future resolves and the watchdog with it.
                fake_engine.finish_pump()

                # Deadlock guard only — not an ordering assertion.
                done, _pending = await asyncio.wait({watchdog}, timeout=DEADLOCK_GUARD_S)
                assert watchdog in done, "the watchdog must resolve when the pump-finish gate opens"
            finally:
                watchdog.cancel()
                with contextlib.suppress(asyncio.CancelledError):
                    await watchdog
