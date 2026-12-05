"""The run ritual: the driver's startup policy over the core's startup ritual.

GLOSSARY.md *Run ritual*: the cockpit's thin startup adapter over the driver
seam and the session consumer. It sits strictly behind the ``run()`` phase gate
and owns no engine ordering, because the core already owns all of it:

- the session consumer takes the engine's ONE event hand-off
  (``EngineDriver::claim_consumer``), and its ``resume`` is that claim's one
  use (``EngineDriver::run``), so production cannot start without an attached
  consumer — attachment is a type fact, not an ordering convention;
- the pump-session table (``arb_engine/pump_session.rs``) refuses every move
  from a pose it does not admit: a second ``run``, a move in flight, a move
  after teardown;
- the engine session's start boundary orders its own launches (each arm's feed
  pump and the head edge before any driver loop), and the host's driver FSM owns
  per-facet enable/start legality.

What remains here is driver policy, which no engine can own:
:class:`StartupPlan` (the facet set one boot enables and whether registration
runs at all), the Python task lifetime (the drain task's spawn and the
registration hand-off's scheduling), the registration-owned construction
context, the session-end watch, and the Python-state trim. The ritual's states
are the live handles of that policy — never a phase table of its own.

The host is the :class:`~degenbot.runner.session.Session` that owns the run's
state: the ritual reads its collaborators, hands the consumer and registration
tasks straight to the session watch (task membership has one home), and writes
the registration-owned construction context through the session's mutator.
"""

from __future__ import annotations

import asyncio
from dataclasses import dataclass
from typing import TYPE_CHECKING

from degenbot.logging import logger as bot_logger
from degenbot.runner._consume import consume_result_batches
from degenbot.runner._session_watch import SessionEndVerdict
from degenbot.runner.build_paths import (
    BuildPathsOptions,
    ConstructionContext,
    build_paths,
)

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable

    from degenbot.arbitrage import RetryPolicy
    from degenbot.runner.session import Session


@dataclass(frozen=True)
class StartupPlan:
    """The driver policy one startup consumes: the engine work a boot selects.

    Two values, both resolved from the session's own boot facts before any move
    runs: the facet set this boot enables through the host admission gate, and
    whether path registration runs at all.

    - A settlement-active boot hosts the settlement facet and registers paths:
      the settlement pipeline (discovery -> registration -> sims -> submit arm)
      is that facet's seam.
    - A backrun-only boot hosts the active backrun arms and registers nothing:
      nothing under that disposition consumes registered paths, so the
      registration hand-off is skipped and the python-state trim never fires.
      The pump stays live — the hosted drivers it feeds read the head lanes and
      the reconcile guard, not registered paths.
    """

    facets: tuple[str, ...]
    register_paths: bool

    @classmethod
    def resolve(cls, session: Session) -> StartupPlan:
        """Resolve the plan from the session's resolved boot facts.

        The enabled-facet set is a data read over the same readiness view the
        boot gate consumed; the ceremony that enables it and boots its drivers
        is the engine's.

        Args:
            session: The started session whose run phase the plan governs.

        Returns:
            The plan this startup consumes.

        """
        if session.settlement_active:
            return cls(facets=("settlement",), register_paths=True)
        view = session.readiness
        assert view is not None, "start() resolved the readiness before run()"
        return cls(facets=tuple(view.active_backrun_facets), register_paths=False)


class RunRitual:
    """The driver's startup policy behind ``Session.run()``.

    :meth:`run` is the one entry: it takes the session's hand-off into the
    consumer, arms the engine through that consumer's claim, hands the drain task
    to the session watch, schedules the registration hand-off, and watches the
    session's task set to its end. Each move reads the previous one's product, so
    the sequence is the policy; the engine's own ordering inside it is the
    core's, and no move here can admit a pose the core would refuse.
    """

    def __init__(self, session: Session) -> None:
        """Bind the session the ritual drives.

        Args:
            session: The started session whose run-phase handles the ritual
                writes.

        """
        self._session = session

    async def run(self) -> SessionEndVerdict:
        """Drive one startup to its session end.

        Returns:
            The session-end verdict from the main loop.

        """
        plan = StartupPlan.resolve(self._session)
        await self._attach_consumer()
        await self._arm_engine(plan)
        self._attach_drain()
        self._schedule_registration(plan)
        return await self._await_session_end()

    # ── The startup moves ─────────────────────────────────────────────

    async def _attach_consumer(self) -> None:
        """Build the sim/submit pipeline and the session's core event consumer.

        The pipeline comes first (a refusal — no sim context, non-Alloy provider
        — aborts the run before the pump resumes), then the consumer takes the
        engine's one event hand-off. Nothing is spawned yet: the drain task
        starts once the pump is armed, so the stream's first event cannot race a
        loop that production has not started under.

        """
        session = self._session
        await session.build_pipeline()
        await session.build_consumer()

    async def _arm_engine(self, plan: StartupPlan) -> None:
        """Enable the plan's facets, then arm the pump, then boot the hosted I/O.

        Three engine moves in the engine's order: the facets enable through the
        host admission gate (a hosted driver's loop starts only for an ENABLED
        facet), the consumer's ``resume`` consumes the session's one consumer
        claim — the driver's ``run``, which owns the auto-backfill and refuses
        every pose the pump-session table does not admit — and the deferred
        hosted I/O launches once the pump is armed, so each driver's loop finds a
        live head source.

        Args:
            plan: The resolved startup policy this boot consumes.

        """
        session = self._session
        facets = list(plan.facets)
        bot_logger.info(
            f"[host-arms] hosted facets enabled: {', '.join(facets) if facets else 'NONE'}"
        )
        actors = session.actors
        assert actors is not None, "the run ritual drives a started session"
        consumer = session.consumer
        assert consumer is not None, "the consumer is built before the engine arms"
        engine = actors.engine_registry.engine
        engine.enable_facets(facets)
        await consumer.resume()
        engine.start_hosted_session()

    def _attach_drain(self) -> None:
        """Start the consumer task and attach it to the session watch.

        The task's lifetime is the session's: the watch holds it for the whole
        main loop, and its retrieval cancels and reaps the consumer when the
        pump ends outside ``stop()``.

        """
        session = self._session
        actors = session.actors
        assert actors is not None, "the run ritual drives a started session"
        consumer = session.consumer
        assert consumer is not None, "the consumer is built before the engine arms"
        adapter = actors.consumer or consume_result_batches
        consumer_task = asyncio.create_task(
            adapter(session.block_loop(), consumer),
            name="result-consumer",
        )
        # The task goes straight to the watch: task membership has one home.
        session.session_watch.attach(
            consumer_task=consumer_task,
            watchdog_factory=session.pump_finished_watchdog,
        )

    def _schedule_registration(self, plan: StartupPlan) -> None:
        """Schedule the registration hand-off — or skip it entirely.

        The scheduler is data (the production default is
        ``asyncio.create_task``), so the hand-off's coroutine runs as its own
        task and the main loop starts before discovery completes.

        Args:
            plan: The resolved startup policy; a backrun-only boot schedules
                nothing and never trims.

        """
        if not plan.register_paths:
            return
        session = self._session
        actors = session.actors
        assert actors is not None, "the run ritual drives a started session"
        registration_context = self._build_registration_surface()
        task = actors.scheduler(
            self._run_registration_background(
                path_builder=actors.path_builder or build_paths,
                registration_context=registration_context,
                retry_policy=session.cfg.verification_retry_policy,
            )
        )
        # The scheduler seam carries no name, so the ritual restores the
        # registration task's observable name here (the deterministic double's
        # replay task uses the same one).
        task.set_name("registration-background")
        session.attach_registration_context(registration_context)
        # The optional registration member joins the watch-set — the task goes
        # straight to the watch (task membership has one home).
        session.session_watch.attach_registration(task)

    async def _await_session_end(self) -> SessionEndVerdict:
        """Watch the session's task set until it ends; re-raise a fatal registration.

        No startup batch verify precedes this loop — redundant with the
        per-pool two-step verify AND racy at the moving head: a block's
        header can advance ``last_processed_block()`` past a block before its
        Mint log is dispatched (V2-V2-V3 crash at mainnet 25397049). The
        per-pool gates are race-free (frozen-block pin); in-loop drift
        detection stays solver-side. The analyzer keys ``verify_basis`` on
        the per-pool ``[verify-seed]``/``[verify-drain]`` lines.

        Returns:
            The session-end verdict. A fatal registration error comes back as
            the ``RegistrationFailed`` verdict and is re-raised in this
            caller's frame.

        """
        session = self._session
        try:
            verdict = await session.session_watch.wait()
        finally:
            # Main loop ended while registration still climbs (shutdown):
            # the watch stops the dangling background task.
            await session.session_watch.teardown_registration()
        if verdict is SessionEndVerdict.RegistrationFailed:
            error = session.session_watch.registration_error
            assert error is not None
            raise error
        return verdict

    # ── The registration hand-off ─────────────────────────────────────

    def _build_registration_surface(self) -> ConstructionContext | None:
        """Build the construction context for the REAL builder only.

        For the real ``build_paths``, the construction context is built ONCE
        here so the registration task owns it — a separate identity from the
        main-loop state that the trim (``release_python_state()`` + a dropped
        bot ref) never severs. ``build_paths`` boots the engine's crawl and
        parks the session ON this context, so the operator add-a-path surface
        (``enqueue_path`` / ``trigger_discovery``) stays reachable for the
        session's lifetime — including after the trim.
        Injected builders (tests) skip context construction (fakes lack the
        builder surface) and receive ``context=None``.

        Returns:
            The construction context, or ``None`` for an injected builder.

        """
        session = self._session
        actors = session.actors
        assert actors is not None, "the run ritual drives a started session"
        if actors.path_builder is not build_paths:
            return None
        bot = actors.bot
        assert bot is not None, "registration has not trimmed the bot yet"
        return ConstructionContext.for_bot(bot)

    async def _run_registration_background(
        self,
        *,
        path_builder: Callable[..., Awaitable[None]],
        registration_context: ConstructionContext | None,
        retry_policy: RetryPolicy | None,
    ) -> None:
        """Run ``build_paths`` + the post-completion trim as the scheduled hand-off.

        Production decoupling: the hand-off coroutine is scheduled through the
        session's scheduler (the production default ``asyncio.create_task``) so
        the main loop starts before discovery completes. After the builder
        returns, the state-trim runs HERE as the coroutine's own completion
        duty, which the trim guard admits from this coroutine's task while
        refusing an outside mid-climb caller. A fatal verification error
        propagates out of ``build_paths`` and is surfaced by the fail-fast
        channel (the watch's ``RegistrationFailed`` verdict).

        Args:
            path_builder: The registration builder to drive.
            registration_context: The registration-owned construction context.
            retry_policy: The verification retry policy.

        Raises:
            asyncio.CancelledError: Re-raised after the partial trim when
                registration is torn down mid-flight (main-loop shutdown,
                Ctrl-C, or a fatal sim trap).

        Cooperative concurrency note: this coroutine runs on the asyncio loop,
        so it interleaves with the consumer only at ``await`` points
        (synchronous ``build_pool`` FFI calls still briefly occupy the loop
        thread). The pump itself solves on its own tokio thread regardless.

        """
        session = self._session
        actors = session.actors
        assert actors is not None, "the run ritual drives a started session"
        try:
            await path_builder(
                bot=actors.bot,
                engine_registry=actors.engine_registry,
                options=BuildPathsOptions(
                    max_registered_paths=session.cfg.max_registered_paths,
                    discovery_batch_size=session.cfg.discovery_batch_size,
                    progress_interval_secs=session.cfg.reg_progress_secs,
                    retry_policy=retry_policy,
                    context=registration_context,
                    permutation_filter=session.cfg.permutation_filter,
                    startup_discovery=session.cfg.startup_discovery,
                    registration_snapshot=session.cfg.registration_snapshot,
                ),
            )
            session.trim_python_state()
        except asyncio.CancelledError:
            # Registration is being torn down mid-flight (cancelled by the main
            # loop's finally / a Ctrl-C / a fatal sim trap) BEFORE `build_paths`
            # finished. The trim is the SAME teardown as the healthy path: the
            # snapshot read tx closes through the core's retained-tx guard, which
            # drains the tick-map assemblies still holding a handle before it
            # runs its canary — so the cancel branch cannot reproduce the
            # false-positive a bare `Arc::try_unwrap` would report here.
            session.trim_python_state()
            raise
