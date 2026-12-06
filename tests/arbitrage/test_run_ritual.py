"""The run ritual's startup policy, driven through its one entry point.

``_run_ritual`` is the cockpit's thin startup adapter over the driver seam
(GLOSSARY.md *Run ritual*). The ordering authority is the CORE's: the session
consumer takes the engine's ONE event hand-off and its ``resume`` is that
claim's one use, and the pump-session table refuses every pose it does not
admit. What the ritual owns is driver policy — the facet set one boot enables
(``StartupPlan``), the Python task lifetime (the drain task's spawn and the
registration hand-off's scheduling), the registration-owned construction
context, and the session-end watch.

Every probe here drives the shipped entry (``RunRitual(session).run()``) or
reads ``StartupPlan.resolve``; none names an internal phase. The ordering
probes pin which move may start before which: the consumer takes the hand-off
before the engine arms, the drain task attaches only once the pump is armed,
and the registration hand-off is scheduled before the main loop.
"""

from __future__ import annotations

import asyncio
from typing import Any

import pytest

from degenbot.runner._consume import consume_result_batches
from degenbot.runner._run_ritual import RunRitual, StartupPlan
from degenbot.runner._session_watch import SessionEndVerdict, SessionWatch
from degenbot.runner._session_construction import InjectedActors
from degenbot.runner._session_phase import PhaseError
from tests.deadlock_guard import DEADLOCK_GUARD_S
from tests.fakes.bot import FakeBot, RecordingPyBot
from tests.fakes.engine import FakeEngineRegistry
from tests.fakes.runner_pipelines import FakeSessionConsumer
from tests.helpers.boot_actors import inline_registration_scheduler
from tests.helpers.session import OFFLINE_RELAY, FakeReadiness, session_for_test


class _RecordingWatch(SessionWatch):
    """The session watch, recording every ritual touch (the ordering facts)."""

    def __init__(self, events: list[str]) -> None:
        super().__init__()
        self.events = events
        self.attached_registration: asyncio.Task[Any] | None = None

    def attach(self, *, consumer_task: Any, watchdog_factory: Any) -> None:
        super().attach(consumer_task=consumer_task, watchdog_factory=watchdog_factory)
        self.events.append("watch-attach")

    def attach_registration(self, registration_task: Any) -> None:
        super().attach_registration(registration_task)
        self.attached_registration = registration_task
        self.events.append("watch-attach-registration")

    async def wait(self) -> SessionEndVerdict:
        self.events.append("main-loop")
        return await super().wait()

    async def teardown_registration(self) -> None:
        self.events.append("teardown-registration")
        await super().teardown_registration()


class _RecordingConsumer(FakeSessionConsumer):
    """The consumer double, recording its start flow into the shared log."""

    def __init__(self, session: Any, executor: Any, events: list[str]) -> None:
        super().__init__(session, executor)
        self._events = events

    def attach(self, engine: Any) -> None:
        super().attach(engine)
        self._events.append("consumer-attach")

    async def resume(self) -> None:
        await super().resume()
        self._events.append("consumer-resume")

    async def run(self) -> dict[str, Any]:
        self._events.append("consumer-run")
        return await super().run()


class _RecordingConsumerFactory:
    """The production consumer factory's shape: take the hand-off, hand back the consumer.

    The core consumer attaches the engine's ONE event hand-off at construction, so
    the factory double does the same and records it — the attach IS the claim that
    makes production impossible before it.
    """

    def __init__(self, events: list[str]) -> None:
        self.events = events
        self.instances: list[_RecordingConsumer] = []

    def __call__(self, session: Any, executor: Any = None) -> _RecordingConsumer:
        consumer = _RecordingConsumer(session, executor, self.events)
        actors = session.actors
        assert actors is not None
        consumer.attach(actors.engine_registry.engine)
        self.instances.append(consumer)
        return consumer


class _StubScheduler:
    """Records scheduled coroutines without driving them; returns a real Task.

    The seam type promises a coroutine->Task factory, so the stub returns a real
    ``asyncio.Task`` (a completed no-op) rather than the bare coroutine; the
    RECORDED coroutine itself is never driven (the stub watch never awaits it).
    """

    def __init__(self) -> None:
        self.scheduled: list[Any] = []
        self.tasks: list[asyncio.Task[Any]] = []

    def __call__(self, coro: Any) -> asyncio.Task[Any]:
        self.scheduled.append(coro)
        coro.close()  # never driven: the SCHEDULED COUNT is the fact under test
        task = asyncio.create_task(asyncio.sleep(0))
        self.tasks.append(task)
        return task


class _RecordingBuilder:
    """A fake path builder: records its kwargs, completes without suspending."""

    def __init__(self, events: list[str]) -> None:
        self._events = events
        self.kwargs: dict[str, Any] | None = None

    async def __call__(self, **kwargs: Any) -> None:
        self._events.append("path-builder")
        self.kwargs = kwargs


def _session(
    events: list[str] | None = None,
    *,
    bot: Any = None,
    registry: Any = None,
    builder: Any = None,
    scheduler: Any = None,
    settlement_active: bool = True,
    readiness: Any = None,
    watch: SessionWatch | None = None,
    consumer_factory: Any = None,
    consumer: Any = None,
) -> Any:
    event_log = events if events is not None else []
    record_consumer = consumer_factory or _RecordingConsumerFactory(event_log)
    return session_for_test(
        bot=bot if bot is not None else FakeBot(events=event_log),
        engine_registry=registry if registry is not None else FakeEngineRegistry(events=event_log),
        path_builder=builder if builder is not None else _RecordingBuilder(event_log),
        consumer_factory=record_consumer,
        consumer=consumer if consumer is not None else consume_result_batches,
        scheduler=scheduler if scheduler is not None else inline_registration_scheduler,
        settlement_active=settlement_active,
        readiness=readiness if readiness is not None else FakeReadiness(),
        session_watch=watch,
        relay_posture=OFFLINE_RELAY,
    )


def _hanging_consumer(events: list[str]) -> Any:
    async def _c(*args: Any, **kwargs: Any) -> None:
        events.append("consumer")
        await asyncio.Event().wait()

    return _c


class TestStartupPlan:
    """The one driver policy input: the facet set and the registration mode."""

    def test_a_settlement_active_boot_hosts_the_settlement_facet(self) -> None:
        plan = StartupPlan.resolve(_session(settlement_active=True))

        assert plan.facets == ("settlement",)
        assert plan.register_paths is True

    def test_a_backrun_only_boot_hosts_the_active_arms_and_registers_nothing(self) -> None:
        readiness = FakeReadiness(active_backrun_facets=["txpool_backrun"], settlement_active=False)

        plan = StartupPlan.resolve(_session(settlement_active=False, readiness=readiness))

        assert plan.facets == ("txpool_backrun",)
        assert plan.register_paths is False


class TestStartupOrder:
    async def test_the_engine_moves_land_between_the_hand_off_and_the_drain(self) -> None:
        events: list[str] = []
        watch = _RecordingWatch(events)
        session = _session(events, watch=watch)

        verdict = await RunRitual(session).run()

        assert verdict is SessionEndVerdict.PumpEnded
        # The deterministic scheduler drives the hand-off inline, so the
        # builder + the trim it completes land before the watch learns the
        # registration task; the startup ordering around them is what the
        # sequence pins.
        assert events == [
            "consumer-attach",
            "enable_facets",
            "consumer-resume",
            "start_hosted_session",
            "watch-attach",
            "path-builder",
            "release",
            "watch-attach-registration",
            "main-loop",
            "consumer-run",
            "teardown-registration",
        ]

    async def test_the_consumer_holds_the_hand_off_before_the_engine_arms(self) -> None:
        """The consumer owns the engine's one hand-off, so it exists first.

        ``resume`` is the claim's one use, and the hosted launch follows it:
        the drain task attaches only once the pump is armed, because the stream
        it iterates is opened by the arm itself.
        """
        events: list[str] = []
        watch = _RecordingWatch(events)
        session = _session(events, watch=watch)

        await RunRitual(session).run()

        consumer = session.consumer
        assert isinstance(consumer, _RecordingConsumer)
        assert consumer.calls == ["attach", "resume", "run"], "the start flow is the core's"
        assert events.index("consumer-attach") < events.index("enable_facets")
        assert events.index("consumer-resume") < events.index("start_hosted_session")
        assert events.index("start_hosted_session") < events.index("watch-attach")
        assert consumer.attached_to is session.actors.engine_registry.engine

    async def test_a_second_run_is_refused_by_the_core_phase_gate(self) -> None:
        """Startup is over once the run phase is Running: the core table refuses.

        The refusal is the Rust host's ``SessionPhase`` verdict (translated by
        ``PhaseError``), never a startup-machine state of the driver's own.
        """
        session = _session()

        await session.run()

        with pytest.raises(PhaseError, match="run\\(\\) requires phase 'started'"):
            await session.run()


class TestSchedulerAsData:
    def test_injected_actors_default_scheduler_is_production(self) -> None:
        assert InjectedActors().scheduler is asyncio.create_task

    async def test_registration_runs_schedules_exactly_one_task(self) -> None:
        scheduler = _StubScheduler()
        events: list[str] = []
        watch = _RecordingWatch(events)
        session = _session(events, scheduler=scheduler, watch=watch)

        await RunRitual(session).run()

        assert len(scheduler.scheduled) == 1
        assert watch.attached_registration is scheduler.tasks[0]

    async def test_production_scheduler_names_the_registration_task(self) -> None:
        """The production default scheduler cannot carry a task name through
        the seam, so the ritual restores the observable name the registration
        background task carries."""
        events: list[str] = []
        watch = _RecordingWatch(events)
        session = _session(events, scheduler=asyncio.create_task, watch=watch)

        await RunRitual(session).run()

        task = watch.attached_registration
        assert isinstance(task, asyncio.Task)
        assert task.get_name() == "registration-background"
        await task  # the fake builder completes without suspending: reap it

    async def test_a_backrun_only_boot_schedules_nothing_and_never_trims(self) -> None:
        scheduler = _StubScheduler()
        events: list[str] = []
        watch = _RecordingWatch(events)
        bot = FakeBot(events=events)
        session = _session(
            events,
            bot=bot,
            scheduler=scheduler,
            settlement_active=False,
            watch=watch,
        )

        await RunRitual(session).run()

        assert scheduler.scheduled == []
        assert watch.attached_registration is None
        assert session.registration_context is None
        assert "watch-attach-registration" not in events
        assert bot.released is False


class TestRegistrationHandoff:
    async def test_registration_hands_the_session_data_to_the_builder(self) -> None:
        events: list[str] = []
        builder = _RecordingBuilder(events)
        session = _session(events, builder=builder)
        assert session.actors is not None
        bot = session.actors.bot
        engine_registry = session.actors.engine_registry

        await RunRitual(session).run()

        assert session.actors is not None
        # The hand-off ran inline (the deterministic scheduler), so read the
        # identities it was handed before the trim drops the bot ref.
        assert builder.kwargs is not None
        assert builder.kwargs["bot"] is bot
        assert builder.kwargs["engine_registry"] is engine_registry
        # An injected builder has no construction surface: context=None.
        assert builder.kwargs["options"].context is None

    async def test_trim_runs_inside_the_registration_handoff(self) -> None:
        bot = FakeBot()
        session = _session(bot=bot)

        await RunRitual(session).run()

        assert bot.released is True
        assert session.actors is not None
        assert session.actors.bot is None

    async def test_backrun_only_boot_enables_the_active_hosted_arms(self) -> None:
        readiness = FakeReadiness(active_backrun_facets=["txpool_backrun"], settlement_active=False)
        session = _session(settlement_active=False, readiness=readiness)

        await RunRitual(session).run()

        assert session.actors is not None
        assert session.actors.engine_registry.engine.resume_facets == ["txpool_backrun"]

    async def test_settlement_active_boot_hosts_no_backrun_lane(self) -> None:
        session = _session(settlement_active=True)

        await RunRitual(session).run()

        assert session.actors is not None
        # The settlement facet is the only enabled facet under that disposition:
        # its driver loop is the pump session's lifetime, so the host boots and
        # folds it like any other driver while no backrun lane is hosted.
        assert session.actors.engine_registry.engine.resume_facets == ["settlement"]

    async def test_cancelled_registration_closes_the_read_tx_after_the_assemblers(
        self,
    ) -> None:
        """The hand-off's CancelledError semantics: the same trim, in order.

        A cancelled registration unwinds its builder (releasing the tick-map
        handle that builder held) before the trim runs, so the read-tx close sees
        a sole holder. CancelledError still propagates; the rest of the trim runs.
        """
        started = asyncio.Event()
        calls: list[str] = []
        py_bot = RecordingPyBot(calls)

        async def hanging_builder(**kwargs: Any) -> None:
            py_bot.acquire_tick_map_handle()
            started.set()
            try:
                await asyncio.Event().wait()
            finally:
                py_bot.release_tick_map_handle()

        bot = FakeBot(py_bot=py_bot)
        session = _session(bot=bot)
        task = asyncio.create_task(
            RunRitual(session)._run_registration_background(
                path_builder=hanging_builder,
                registration_context=None,
                retry_policy=None,
            )
        )
        # Deadlock guard only — not an ordering assertion: the hanging builder
        # sets ``started`` before parking, so the edge is the gate. The budget only
        # turns "registration never started" into a named failure.
        await asyncio.wait_for(started.wait(), timeout=DEADLOCK_GUARD_S)
        task.cancel()

        with pytest.raises(asyncio.CancelledError):
            await task

        # The assembler released before the canary ran; the rest of the trim ran.
        assert calls == ["assembler_acquired", "assembler_released", "close_snapshot_tx"]
        assert bot.released is True

    async def test_registration_failure_surfaces_through_the_watch_verdict(self) -> None:
        """A fatal registration error takes the watch's RegistrationFailed
        verdict and re-raises in the caller's frame."""
        boom = RuntimeError("registration failed")

        def raising_builder(**kwargs: Any) -> None:
            raise boom

        events: list[str] = []
        session = _session(
            events,
            consumer=_hanging_consumer(events),
            builder=raising_builder,
            scheduler=inline_registration_scheduler,
            watch=SessionWatch(),
        )

        with pytest.raises(RuntimeError, match="registration failed"):
            await RunRitual(session).run()
