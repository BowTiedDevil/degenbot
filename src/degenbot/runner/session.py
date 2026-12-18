"""The cockpit session: one owner of a pump session's coordination state.

A :class:`Session` is the ONE home for what a running pump session needs and
knows: the typed config, the resolved actors, the dispatcher, the block clock,
the sim context, the run-phase handles (the registration context and the
pipelines), the submission-smoke FSM, and the lifecycle FSM. Nothing is mirrored
on a facade — readers consult the session, and mutations ride its mutators.

The class stays whole. Its three self-contained neighbours are extracted
instead: the lifecycle FSM (:mod:`~degenbot.runner._session_phase`), the
construction records and their one conversion
(:mod:`~degenbot.runner._session_construction`), and the process-signal guard
(:mod:`~degenbot.runner._session_signals`) each answer a question that needs no
session state, while every coordination verb here reads several of this class's
fields at once. Decomposing those verbs would hand each collaborator the same
five-to-eight-field bundle — an interface as wide as the code behind it — and
would replace the one-mutator write discipline with several holders able to
write the same field, which is the silent-staleness hazard this owner exists to
kill.

The run's tasks are not session state: the session watch owns their membership,
cancellation, and reaping.

The lifecycle is the Rust host's ``SessionPhase`` table (``strategy_host.rs``),
read through ``degenbot._ffi.session_phase_next``;
:class:`~degenbot.runner._session_phase.SessionPhase` translates that verdict
and never authors the transition matrix, and
:class:`~degenbot.runner._session_phase.PhaseError` is its Python refusal
surface.

The startup policy is the run ritual (:mod:`~degenbot.runner._run_ritual`),
which takes a session — not a runner — and drives consumer-attach → ``resume()``
→ watch-attach → registration → main loop over it; the engine ordering inside
those moves is the Rust driver's (the consumer's claim and the pump-session
table), not the ritual's.

:class:`~degenbot.runner.bot_runner.BotRunner` is the operator shell over one
session: ``start / run / enqueue_path / trigger_discovery / shutdown``.
"""

from __future__ import annotations

import asyncio
import gc
import inspect
from dataclasses import dataclass, field, replace
from typing import TYPE_CHECKING, Any, Self, cast

from degenbot.dispatch import (
    BatchExecutor,
    Dispatcher,
    ExecutionProbeRequest,
    ProbeExecutor,
    ProbeReport,
    SimulateContext,
)
from degenbot.logging import logger as bot_logger
from degenbot.runner._actors import build_sim_ctx, mint_relay_posture, resolve_readiness
from degenbot.runner._consume import BlockLoop
from degenbot.runner._dispatch import RelayFanOut, SubmissionSmoke
from degenbot.runner._render import DisplayPolicy
from degenbot.runner._run_ritual import RunRitual
from degenbot.runner._session_construction import (
    InjectedActors,
    ResolvedSessionActors,
    SessionBoot,
    SessionConstructionGate,
)
from degenbot.runner._session_phase import PhaseError, SessionPhase
from degenbot.runner._session_signals import SignalGuard
from degenbot.runner._session_watch import SessionWatch
from degenbot.runner._sim_submit import ProbeCapital
from degenbot.runner.diag import arm_diagnostics
from degenbot.uniswap.deployments import EthereumMainnetUniswapV4

if TYPE_CHECKING:
    from degenbot.runner._relay_posture import RelayPosture
    from degenbot.runner._session_watch import SessionEndVerdict
    from degenbot.runner.build_paths import ConstructionContext
    from degenbot.runner.config import ArbitrageConfig
    from degenbot.strategy import StrategyReadinessView


async def _boot_engine(
    cfg: ArbitrageConfig,
    actors: ResolvedSessionActors,
) -> tuple[Dispatcher, SimulateContext | None]:
    """Fetch the head block and run the engine's pre-resume ritual.

    The snapshot->WS gap is closed automatically inside
    ``BlockPump::start_from_snapshot`` at resume: ``start()`` only subscribes and
    sets up the verify config, and resume drives both the backfill and the live
    loop. The DB snapshot is loaded eagerly at Bot construction via
    ``Bot::load_snapshot_from_db``, so the seed ``S`` comes from the core
    ``BotState`` and there are no snapshot kwargs.

    Args:
        cfg: The session's typed config (the node endpoints the ritual dials).
        actors: The session's resolved collaborators.

    Returns:
        The dispatch state seeded at the session's head block, and the sim
        context (``None`` for a non-Alloy provider).

    Raises:
        RuntimeError: If the latest-block fetch answers nothing.

    """
    latest_block = await actors.async_w3.get_block("latest")
    if latest_block is None:
        msg = "Failed to fetch the latest block at session start"
        raise RuntimeError(msg)
    current_block = latest_block["number"]

    dispatcher = Dispatcher.for_block(current_block)
    sim_ctx = build_sim_ctx(cfg, actors.async_w3, actors.engine_registry)
    backfill_target = actors.engine_registry.start(
        cfg.node_http,
        cfg.node_ws,
        verify_state_view=EthereumMainnetUniswapV4.state_view.address,
    )
    if backfill_target > current_block:
        dispatcher.advance_block(backfill_target)
    return dispatcher, sim_ctx


def _close_engine(actors: ResolvedSessionActors) -> None:
    """Close the engine behind ONE actor record - the session's one stop move.

    A close failure propagates: ``shutdown()`` must not report a completed
    teardown while the pump may still be running. The boot's failure path wraps
    this in ``_close_engine_best_effort`` so a torn-down engine never masks the
    original in-flight exception.

    Args:
        actors: The actor record whose engine is closed.

    """
    actors.engine_registry.engine.close()


def _close_engine_best_effort(actors: ResolvedSessionActors) -> None:
    """Close the engine during a failure unwind without masking the original.

    Args:
        actors: The actor record whose engine is closed.

    """
    try:
        _close_engine(actors)
    except Exception as exc:
        bot_logger.error(
            f"[shutdown] engine.close() failed while unwinding a boot failure: {exc!r}"
        )


@dataclass  # ruff:ignore[too-many-public-methods] -- the read surface IS the session's API: each boot-payload view is one fact read as data, so folding them into accessors would widen the interface without narrowing the code behind it
class Session:
    """One pump session: the owner of the cockpit's coordination state.

    Built in the ``New`` phase (config + the DI value only), then
    :meth:`start` assigns the frozen
    :class:`~degenbot.runner._session_construction.SessionBoot` payload once, on
    success. The payload is the ONE post-start state fact: it is ``None`` exactly
    while the session has never completed a boot, and a boot refused after the
    engine subscribed closes that engine at the failure site and assigns nothing,
    so a retried boot rebuilds from ``New``.

    The block clock is NOT a session field: the Rust session consumer advances
    the session's dispatcher, and every reader consults it there (a Python
    mirror froze at ``start()`` while the consumer advanced — the silent-staleness
    hazard the session exists to kill).

    Write discipline: downstream modules (the run ritual, the drain, the trim)
    read fields directly but mutate ONLY through the owner's mutators
    (``attach_registration_context`` / ``drop_bot`` / ``build_pipeline`` /
    ``build_consumer``) — remote attribute pokes are forbidden.

    The mutable run-phase handles are the session's own lifecycle facts:
    ``registration_context`` is written by the run ritual through the mutator
    above, and ``sim_submit_pipeline`` attaches once its producer lands (after
    ``start()``, by design). The run's TASKS are not among them — the session
    watch is the one home for their membership, cancellation, and reaping.
    """

    cfg: ArbitrageConfig
    #: The construction inputs. :meth:`start` consumes them at its one
    #: resolution, so a started session carries the resolved record as its only
    #: holder of a collaborator.
    injected: InjectedActors = field(default_factory=InjectedActors)
    install_sigint: bool = True
    phase: SessionPhase = SessionPhase.NEW
    #: The ONE booted-state payload: ``None`` exactly while the session has never
    #: completed a boot. A boot refused after the engine subscribed closes that
    #: engine at the failure site and assigns nothing here, so every booted verb
    #: reads this one presence fact through :attr:`booted`.
    boot: SessionBoot | None = None
    #: Whether this session already armed the incident-diagnostic harnesses. The
    #: harnesses are process-global (thread pairs, ``faulthandler``), so a retried
    #: boot arms them once rather than once per attempt.
    diagnostics_armed: bool = False
    #: The per-session silent-veto smoke FSM (streak + throttle clock). Built
    #: with the session, so a streak can never leak into the next session.
    submission_smoke: SubmissionSmoke = field(default_factory=SubmissionSmoke)
    #: The one owner of the pump session's end-state (watch-set, verdict,
    #: teardown duties).
    session_watch: SessionWatch = field(default_factory=SessionWatch)
    #: The concurrent sim fan-out + single ordered submitter, attached by
    #: :meth:`build_pipeline` when the run ritual starts the consumer.
    sim_submit_pipeline: BatchExecutor | None = None
    #: The explicit execution probes' executors, ONE per capital posture. Each
    #: value is the core's correlated, non-submitting probe executor: a call owns
    #: its outcome, so there is no lane to serialize, no lock to hold, and no
    #: abandoned row to reap. A concurrent call keeps its own reference while it
    #: runs, so replacing a cache entry cannot strand it.
    probe_executors: dict[ProbeCapital, ProbeExecutor] = field(default_factory=dict)
    #: The session's relay broadcast providers (one dial per URL, cached for the
    #: session's life). Owned here so two sessions in one interpreter never share
    #: a fan-out.
    relay_fan_out: RelayFanOut = field(default_factory=RelayFanOut)
    #: The session's core event consumer (the ONE consume loop), attached by
    #: :meth:`build_consumer`; ``None`` before the run ritual builds it.
    consumer: Any | None = None
    #: The registration-owned construction context (written by the run ritual
    #: for the real builder; ``None`` for injected builders). It parks the
    #: engine's booted crawl session — the operator add-a-path surface — and the
    #: main-loop trim never severs it.
    registration_context: ConstructionContext | None = None
    #: The process SIGINT disposition this session's run owns. The guard binds the
    #: stop funnel once the session holds actors to stop, and restores the
    #: disposition it replaced on teardown.
    signals: SignalGuard = field(default_factory=SignalGuard, repr=False)

    # ── Booted state ────────────────────────────────────────────────
    @property
    def booted(self) -> SessionBoot:
        """The boot payload — the ONE post-start presence fact.

        Every verb that needs booted state reads it here, so the session has one
        refusal spelling instead of a guard per field. The phase stays the
        legality authority (:class:`PhaseError`); this is the same fact read as
        state rather than as a legality verdict.

        Returns:
            The session's boot payload.

        Raises:
            PhaseError: If the session never completed a boot.

        """
        boot = self.boot
        if boot is None:
            msg = "the session has no boot payload: it never completed a boot"
            raise PhaseError(msg)
        return boot

    @property
    def actors(self) -> ResolvedSessionActors | None:
        """The resolved collaborators (``None`` before a boot completes)."""
        boot = self.boot
        return None if boot is None else boot.actors

    @property
    def dispatcher(self) -> Dispatcher | None:
        """The dispatch state (``None`` before a boot completes)."""
        boot = self.boot
        return None if boot is None else boot.dispatcher

    @property
    def sim_ctx(self) -> SimulateContext | None:
        """The sim context (``None`` before a boot, or for a non-Alloy provider)."""
        boot = self.boot
        return None if boot is None else boot.sim_ctx

    @property
    def readiness(self) -> StrategyReadinessView | None:
        """The readiness view the boot resolved (``None`` before it, or for a test seam)."""
        boot = self.boot
        return None if boot is None else boot.readiness

    @property
    def settlement_active(self) -> bool:
        """The resolved settlement-arm disposition (``False`` before a boot)."""
        boot = self.boot
        return False if boot is None else boot.settlement_active

    @property
    def relay_posture(self) -> RelayPosture | None:
        """The relay posture this boot minted (``None`` before a boot, backrun-only, or dry-run)."""
        boot = self.boot
        return None if boot is None else boot.relay_posture

    # ── Lifecycle ───────────────────────────────────────────────────
    async def start(self) -> Self:
        """Build the boot payload and run the engine's pre-resume ritual.

        The activation gate resolves FIRST, before the actor record — and so
        before the engine that registers the facets — exists: a fleet the gate
        refuses leaves no registered facet and no posture behind. The actors
        then resolve, the engine's pre-resume ritual runs over them, and the
        resolved state lands as ONE frozen payload assigned once.

        Stops at ``subscribed`` — BEFORE ``resume()``. Zero result batches emit
        during this window (the pump isn't running), so ``run()`` can attach the
        consumer in the gap before ``resume()`` without a stale-backlog window.
        Idempotent via the phase alone: re-entry once Started is a no-op;
        Running/Closed re-entry raises :class:`PhaseError`.

        A refusal after the actor record exists (a missing latest block, the
        engine's pre-resume ritual, a SIGINT bind the process refuses) propagates
        unchanged, and it closes that engine at the failure site: the boot owns the
        stop duty for everything it started, so nothing waits on a ``shutdown()`` a
        failed boot never reaches. The payload assignment, the handler bind, and
        the phase move are ONE protected region, so a refused bind leaves the
        phase ``New`` and no payload, and the retry rebuilds from scratch without
        leaking the engine the refusal closed.

        Returns:
            The started session.

        """
        if self.phase is SessionPhase.STARTED:
            return self
        next_phase = self.phase.on_start()

        cfg = self.cfg
        self._arm_diagnostics_once()

        # ── The activation gate, before any actor exists ──
        # Building the actor record builds the engine, and the engine's
        # construction IS facet registration: the boot's facet table reads
        # `strategy.<facet>.active` for every strategy. So the gate settles the
        # fleet first, and a boot it refuses leaves no engine, no registered
        # facet, and no posture behind — the session reports exactly the nothing
        # it runs. An endpointless active settlement arm refuses here, before a
        # host, a session, or the process-global settlement lane exists.
        gate = SessionConstructionGate.from_injected(self.injected)
        # The gate resolves ONCE and the session caches the value; the run ritual
        # consumes that data rather than re-reading the verdict, while the
        # refusal rule stays with the Rust config validation.
        readiness = resolve_readiness(gate.readiness)
        # The settlement arm resolves before the engine exists: the posture
        # minter and run()'s dispositions read this ONE resolved fact, so the
        # session can never carry a posture the arm disagrees with.
        settlement_active = self._resolve_settlement_arm(readiness)
        relay_posture = (
            self.injected.relay_posture
            if self.injected.relay_posture is not None
            else mint_relay_posture(
                settlement_active=settlement_active,
                live=not cfg.dry_run,
                endpoints=gate.settlement_endpoints,
            )
        )

        # ── The one conversion: construction inputs -> the runtime record ──
        built = ResolvedSessionActors.build(cfg, self.injected, gate)
        actors = cast("ResolvedSessionActors", await built) if inspect.isawaitable(built) else built

        # The resolved record reaches its engine from here, so the boot owns the
        # stop duty for everything it starts: a refusal below closes that engine
        # now rather than leaving it to a shutdown() this call never returns to.
        try:
            dispatcher, sim_ctx = await _boot_engine(cfg, actors)
        except BaseException:
            _close_engine_best_effort(actors)
            raise

        try:
            self.boot = SessionBoot(
                actors=actors,
                dispatcher=dispatcher,
                sim_ctx=sim_ctx,
                readiness=readiness,
                settlement_active=settlement_active,
                relay_posture=relay_posture,
            )
            self._install_sigint_handler()
            self.phase = next_phase
        except BaseException:
            self.boot = None
            _close_engine_best_effort(actors)
            raise
        # The inputs are consumed by the resolution they fed: from here the
        # resolved record is the session's only holder of a collaborator, which
        # is what makes the post-registration trim's bot release the real one.
        self.injected = InjectedActors()
        return self

    def _arm_diagnostics_once(self) -> None:
        """Arm the incident-diagnostic harnesses at the session's first boot attempt.

        The harnesses are process-global (a tracemalloc diff thread pair, the
        /proc RSS CSV sampler, and faulthandler's repeat dump) and the typed
        config is the loader's, so the session arms them once: a retried boot
        must not start a second thread pair. Two sessions in one interpreter
        still arm independently, which is why the latch is the session's.
        """
        if self.diagnostics_armed:
            return
        arm_diagnostics(self.cfg.diag)
        self.diagnostics_armed = True

    async def run(self) -> SessionEndVerdict:
        """Run the cockpit main loop until the consumer task ends.

        Requires the ``Started`` phase — the session phase machine
        (:class:`PhaseError`, delegating to the Rust host's ``SessionPhase``
        table) owns the lifecycle gate. The startup policy is the run ritual's
        (:mod:`~degenbot.runner._run_ritual`): this method is the thin phase-gated
        drive over it, and the engine ordering inside that policy is the Rust
        driver's.

        Returns:
            The session's end verdict (the session watch's ranking over how the
            run ended).

        """
        self.phase = self.phase.on_run()
        return await RunRitual(self).run()

    async def shutdown(self) -> None:
        """Signal the Rust core to stop the pump (best-effort).

        Safe to call at any point in the lifecycle — before ``start()`` finished
        (there are no actors yet), after ``run()`` exited, or from a
        ``SIGINT``/``KeyboardInterrupt`` handler. Mirrors the Rust ``stop()``
        contract: idempotent, sets the shutdown flag + aborts the pump task so
        the WS stream's ``combined.next().await`` unblocks immediately (60s
        cold-shutdown otherwise). Any exception is swallowed and logged so a
        partial-startup teardown can't mask the original in-flight exception.

        This is the one place that closes the Rust core's pump: aborting the
        pump task unblocks the WS stream's ``combined.next().await`` immediately
        instead of waiting for the 60s cold-shutdown path.
        """
        # Closed from ANY phase: teardown (SIGINT, partial startup, post-run)
        # may reach here at any point; idempotent by design, and the Rust host's
        # SessionPhase table owns the verdict.
        self.phase = self.phase.on_shutdown()
        self._stop_engine()
        # ADR-043 §6: flush the telemetry providers BEFORE this session — and
        # the Rust core's tokio runtime behind it — is torn down. An OTLP batch
        # flushed after runtime teardown exports nothing, so the tail of a run
        # would be silently lost. None-safe when telemetry is off.
        try:
            from degenbot.telemetry import flush_telemetry as _flush_telemetry

            _flush_telemetry()
        except Exception as exc:
            bot_logger.debug(f"[shutdown] telemetry flush failed: {exc!r}")

    async def close(self) -> None:
        """Tear the session down: stop the pump, restore SIGINT, reap the watch.

        The ordering rationale: the pump must be stopped BEFORE the consumer
        task is cancelled. The consumer awaits ``engine.__anext__()`` which
        blocks on the pump's result channel; cancelling the consumer first
        leaves the pump's WS task running on the shared tokio runtime, blocking
        process exit until the WS subscription closes itself (up to 60s on a
        silent stream). Stopping the pump first closes the channels -> the
        consumer's next ``__anext__`` raises ``StopAsyncIteration`` -> the
        consumer task ends cleanly.

        The seam between the two halves is permanent. Stopping the pump is
        engine-owned — one latch/abort/join contract shared by every driver —
        while cancelling an asyncio task is host-side by nature, so neither half
        can absorb the other and their ordering lives at this call site.
        """
        await self.shutdown()
        self._restore_sigint_handler()
        # The consumer-cancel duty lives on the session watch — its teardown()
        # re-checks the registration + watchdog drains (idempotent no-ops once
        # run() unwound) and cancels the consumer AFTER the pump was stopped
        # above.
        await self.session_watch.teardown()

    async def __aenter__(self) -> Self:
        """Hand the started session to the ``async with`` block.

        Returns:
            The started session.

        """
        await self.start()
        return self

    async def __aexit__(self, *exc: object) -> None:
        """Tear the session down; never suppresses the in-flight exception.

        Args:
            *exc: The in-flight exception triple (unused).

        """
        await self.close()

    # ── Operator add-a-path and dry-run execution probes ─────────────
    async def probe_path(
        self,
        path_id: int,
        *,
        optimal_input: int,
        capital: ProbeCapital = ProbeCapital.SELF_FUND,
    ) -> ProbeReport:
        """Quote and execute one explicit amount vector through the probe executor.

        This is a dry-run encoding/execution probe, not a solver admission. It
        derives exact-input hop outputs at the current pool state, states them as
        ONE typed :class:`ExecutionProbeRequest`, and lets the ordinary assembly,
        production encoder, and EVM2 simulation report what the vector does.

        NON-SUBMITTING BY CONSTRUCTION. The call goes to the core's dedicated
        probe executor (:class:`ProbeExecutor`), whose construction cannot name a
        signer, a nonce lane, a submit provider, a relay fan-out, or a broadcast
        target. That is why there is no dry-run flag, no refusal, and no
        submission record to check: there is no submit stage to reach.

        CORRELATED BY CONSTRUCTION. The probe executor hands each call its own
        outcome through that call's own channel, so concurrent probes need no
        serialization: two callers may interleave freely and each still receives
        the report its own row produced. A cancelled or timed-out caller aborts
        the stage it spawned rather than leaving its outcome queued, so a later
        probe cannot take it.

        The capital posture is ONE value (:class:`ProbeCapital`) rather than a
        ``zero_balance`` flag: ``SELF_FUND`` (the default — the executor's own
        capital, self-funded encoding), ``ZERO_BALANCE`` (that capital stripped,
        in-path-flash encoding), or ``PRODUCTION`` (no capital override at all).
        One probe executor is built per posture and cached in
        :attr:`probe_executors`; a posture change builds its own executor and
        leaves the in-flight call's reference untouched.

        Args:
            path_id: The registered engine path to execute.
            optimal_input: The fixed swap input (wei); must be positive.
            capital: The ONE capital posture this probe assumes.

        Returns:
            The call's own typed report (records + encoded planning rows,
            tagged with the capital posture).

        Raises:
            ValueError: If ``optimal_input`` is not positive, or the path is not
                registered.

        """
        self.phase = self.phase.on_query("probe_path")
        if optimal_input <= 0:
            msg = "probe_path optimal_input must be positive"
            raise ValueError(msg)
        actors = self.booted.actors
        executor = self._probe_executor(actors, capital)
        request = await self._probe_request(
            actors,
            path_id,
            optimal_input=optimal_input,
        )
        return cast("ProbeReport", await executor.probe(request))

    def _probe_executor(
        self, actors: ResolvedSessionActors, capital: ProbeCapital
    ) -> ProbeExecutor:
        """Return the probe executor for ONE capital posture, building it once.

        The construction is the sim half of the session executor's: no signer, no
        nonce seed, no relay dial, and no submit lane. Two concurrent probes that
        both miss the cache can each build their own executor; both are valid,
        and the call holds its own reference for as long as it runs, so the
        cache's last write never disturbs an in-flight call.

        Args:
            actors: The session's resolved actors (the construction seam's owner).
            capital: The capital posture the probe assumes.

        Returns:
            The cached (or freshly built) probe executor for that posture.

        A refused deployment registry surfaces as the FFI's ``ValueError`` (an
        empty registry or two deployments with one identity), never as a Rust
        panic across the boundary.

        """
        executor = self.probe_executors.get(capital)
        if executor is None:
            executor = actors.probe_executor_factory(self, capital)
            self.probe_executors[capital] = executor
        return executor

    async def _probe_request(
        self,
        actors: ResolvedSessionActors,
        path_id: int,
        *,
        optimal_input: int,
    ) -> ExecutionProbeRequest:
        """Quote the path's exact-input vector and state it as one typed request.

        The derivation is the CORE's (``EngineStages::quote_exact_input_path``,
        reached through the FFI's ``quote_execution_probe``): each hop's output is
        priced by its own family's owner — a V2 hop through the production pool
        math over the state snapshotted for the quote, a V3/V4 hop through the
        canonical on-chain quoter at this session's current block, a hooked V4
        pool carrying its hook in its key — and the answer is the request's
        per-hop outputs, consumed inputs, and ONE block context.

        This adapter therefore names only what the session knows: the engine, the
        provider, the path, the fixed input, and the block. It derives no amount
        and holds no per-hop branch. The quote seam's own refusals cross the
        boundary unchanged: a malformed ask (a non-positive input, an
        unregistered path, a hop with no exact-input arm, an amount wider than
        the request's 128-bit fields) arrives as the FFI's ``ValueError``, and a
        refusal the world produced (a missing pool, a pool-math refusal, a
        quoter revert, an unreadable block) as its ``RuntimeError``.

        Args:
            actors: The session's resolved actors.
            path_id: The registered engine path to quote.
            optimal_input: The fixed swap input (wei).

        Returns:
            The typed request the probe executor runs.

        """
        return cast(
            "ExecutionProbeRequest",
            await actors.probe_quote(
                actors.engine_registry.engine,
                actors.async_w3.as_async_alloy(),
                path_id=path_id,
                optimal_input=optimal_input,
                current_block=self.current_block,
            ),
        )

    # ── Operator add-a-path surface ─────────────────────────────────
    async def enqueue_path(
        self,
        path_steps: Any,
        directions: list[bool] | None = None,
    ) -> tuple[int, int]:
        """Add ONE specific path and return its submission sequence and engine path ID.

        Delegates to the engine's booted crawl session (parked on the
        registration-owned construction context); ``path_steps`` + optional
        ``directions`` are the crawl's enqueue shapes.

        Args:
            path_steps: The path's steps (the crawl's enqueue shape).
            directions: Per-step swap directions (``None`` = resolve them).

        Returns:
            The submission sequence and the engine-assigned path ID.

        Raises:
            RuntimeError: if no live crawl session exists (injected fake
                builders have no construction surface, or ``run()`` has not
                run).

        """
        self.phase = self.phase.on_query("enqueue_path")
        session = self._crawl_session()
        if session is None:
            msg = (
                "no live crawl session; add-path unavailable "
                "(injected/fake run, or the crawl is not booted)"
            )
            raise RuntimeError(msg)
        return cast("tuple[int, int]", await session.enqueue_path(path_steps, directions))

    async def trigger_discovery(self, *, bound: int | None = None) -> tuple[str, int, bool]:
        """Trigger a bounded one-shot discovery sweep (on-demand trigger).

        Delegates to the engine's booted crawl session.

        Args:
            bound: The maximum number of paths the sweep processes.

        Returns:
            `(kind, processed, latched)` — `kind` is `"already_covered"` or
            `"swept"`, `processed` is the sweep's path count, and `latched`
            says whether natural completion landed the edition latch.

        Raises:
            RuntimeError: if no live crawl session exists (injected fake
                builders, or ``run()`` has not run).

        """
        self.phase = self.phase.on_query("trigger_discovery")
        session = self._crawl_session()
        if session is None:
            msg = "no live crawl session; on-demand discovery unavailable"
            raise RuntimeError(msg)
        return cast(
            "tuple[str, int, bool]",
            await session.trigger_discovery(bound),
        )

    def _crawl_session(self) -> Any:
        """Resolve the engine's booted crawl session, or ``None`` when there is none.

        The identity is the trim-proof one: ``build_paths`` parks the session on
        the registration-owned construction context, which the main-loop trim
        never severs.

        Returns:
            The live ``CrawlSession``, or ``None``.

        """
        context = self.registration_context
        return None if context is None else context.session

    # ── Run-phase duties ────────────────────────────────────────────
    async def build_pipeline(self) -> BatchExecutor:
        """Build (through the session's factory) and attach the sim/submit pipeline.

        The factory may be async (the production construction dials the relay
        providers + seeds the nonce lane) or sync (a test double observes the
        attach without the Rust sim seam).

        Returns:
            The attached pipeline.

        """
        actors = self.booted.actors
        built = actors.pipeline_factory(self)
        pipeline = await built if inspect.isawaitable(built) else built
        self.sim_submit_pipeline = cast("BatchExecutor", pipeline)
        return self.sim_submit_pipeline

    async def build_consumer(self) -> Any:
        """Build (through the session's factory) and attach the session consumer.

        The factory may be async (the production construction attaches the
        engine's one event hand-off and reads the provider for the advisory
        fee-history sample) or sync (a test double observes the attach without a
        live session).

        Returns:
            The attached session consumer.

        Raises:
            RuntimeError: If the session has no attached sim/submit pipeline
                (the consumer needs the executor it enqueues on).

        """
        actors = self.booted.actors
        pipeline = self.sim_submit_pipeline
        if pipeline is None:
            msg = "the session consumer needs the session's attached sim/submit pipeline"
            raise RuntimeError(msg)
        built = actors.consumer_factory(self, pipeline)
        consumer = await built if inspect.isawaitable(built) else built
        self.consumer = consumer
        return consumer

    def block_loop(self) -> BlockLoop:
        """Assemble the display drain's collaborator record over the built state.

        Returns:
            The drain's collaborators (the dispatch state, the pipeline, the
            render policy, the silent-veto smoke FSM). The block clock and the
            batch work are the core consumer's; the drain renders records only.

        Raises:
            RuntimeError: If the session is not started or has no attached
                sim/submit pipeline.

        """
        boot = self.boot
        pipeline = self.sim_submit_pipeline
        if boot is None or pipeline is None:
            msg = "the drain needs a started session with an attached sim/submit pipeline"
            raise RuntimeError(msg)
        return BlockLoop(
            dispatcher=boot.dispatcher,
            pipeline=pipeline,
            policy=DisplayPolicy.from_cfg(self.cfg),
            smoke=self.submission_smoke,
        )

    @property
    def current_block(self) -> int:
        """The session's block clock — the dispatcher's current block.

        The Rust session consumer advances the dispatcher once per accepted
        header; this reads it, so no Python mirror can freeze behind the loop.

        Returns:
            The block the session is consuming at (0 before the dispatcher
            exists).

        """
        boot = self.boot
        return 0 if boot is None else int(boot.dispatcher.current_block)

    def trim_python_state(self) -> None:
        """Trim redundant Python state once registration is done.

        Refuses while a background registration is live and still climbing: only
        the registration task may trim its own state (its completion hand-off,
        or the cancel branch). Releases the held snapshot read tx, then drops
        the Python-side caches and nulls the session's bot ref so the hot loop
        isn't pinning Python pool objects.

        Raises:
            RuntimeError: If a background registration is still climbing (only
                the registration task may trim its own state).

        """
        # A still-climbing registration owns the crawl's live state, and its
        # completion hand-off is the only place that knows registration is done.
        # Only the registration task may trim while it is live (its own
        # completion hand-off, or its cancel branch); an outside caller is
        # mid-climb and would tear down a live crawl.
        registration_task = self.session_watch.registration_task
        if registration_task is not None and not registration_task.done():
            try:
                current = asyncio.current_task()
            except RuntimeError:  # no running loop: not the registration task
                current = None
            if current is not registration_task:
                msg = (
                    "refusing to trim Python state while background "
                    "registration is still climbing: the crawl is live and "
                    "only the registration task may trim its own state"
                )
                raise RuntimeError(msg)
        actors = self.booted.actors
        registry = actors.engine_registry
        bot = actors.bot
        if bot is None:
            return
        # Release the held snapshot read transaction: `load_snapshot_from_db`
        # opened a deferred read tx so every `assemble_*_tick_map` Db-arm read
        # during `build_paths` shared one frozen DB snapshot. Pool registration
        # is done — commit the tx to release the WAL snapshot so the updater's
        # checkpoint can reclaim `-wal` space for the hot loop. The handle rides
        # the actor record as a typed optional field; no production `getattr`
        # probing of a private member. The close is safe from either branch: the
        # core's retained-tx guard drains the tick-map assemblies still holding a
        # handle before it runs its canary.
        if actors.close_snapshot_tx is not None:
            actors.close_snapshot_tx()

        # Trim redundant Python state — Rust engine owns canonical pool state.
        bot.release_python_state()
        self.drop_bot()  # drop the only Python ref; engine keeps its own Bot ref
        gc.collect()

        bot_logger.info(
            f"[startup] State trimmed — "
            f"{registry.engine.reserve_pair_pool_count()} reserve-pair, "
            f"{registry.engine.v3_pool_count()} V3, "
            f"{registry.engine.v4_pool_count()} V4 pools retained in "
            f"Rust engine; {registry.engine.path_count()} paths registered. "
            f"Entering main loop.",
        )

    async def pump_finished_watchdog(self) -> str:
        """Await the core session-end detection fact for the watch's gather.

        The hotpath timed exit (``HOTPATH_SHUTDOWN_MS``) makes the pump return
        normally after writing its report. Without this watcher the session's
        idle consumer task keeps the process alive forever on a dead engine —
        ``run_bot.sh`` then reports "running" while nothing progresses (the
        post-unwind wedge: gil-probe idle for minutes after the pump exited).
        The completion surface also fires on a pump panic (the pump task owns
        the channel's only sender; unwinding drops it), so this doubles as a
        panic fail-safe.

        The await is the real Rust-backed detection fact for every engine —
        there is no injected-engine/no-surface bypass: test doubles satisfy the
        same awaitable contract (a fake pump that never finishes parks here
        forever, which is exactly the pre-finish consumer shape). The driver
        only reads the core fact — the consumer's teardown is the session
        watch's duty — and the verdict ranking is the core's Session-end fold
        over the fact this returns.

        Returns:
            The core detection-cause name (``PumpFinished`` /
            ``StallWatchdogTripped``); the session watch gathers it as the
            pump-end detection fact and cancels/reaps an idling consumer.

        """
        actors = self.booted.actors
        cause = await actors.engine_registry.engine.session_end_future()
        assert isinstance(cause, str), "the core session-end fact is a cause name"
        bot_logger.warning(
            f"[shutdown] core session-end fact {cause} outside stop() — "
            "the session watch cancels the idling consumer for a graceful teardown"
        )
        return cause

    # ── Mutators (the one write discipline) ─────────────────────────
    def attach_registration_context(self, context: ConstructionContext | None) -> None:
        """Attach the registration-owned construction context.

        The scheduled hand-off's TASK is not stored here — it goes straight to
        the session watch (task membership has one home).

        Args:
            context: The registration-owned construction context (``None`` for
                an injected builder, which has no construction surface).

        """
        self.registration_context = context

    def drop_bot(self) -> None:
        """Release the Python-companion bot ref (the post-registration trim).

        The Rust engine keeps its own ``Bot`` ref; dropping the Python handle
        lets the pool/token objects the trim released be collected. The record
        owns the transition (:meth:`ResolvedSessionActors.release_python_bot`),
        so no caller re-assembles the record to move one field.
        """
        boot = self.booted
        self.boot = replace(boot, actors=boot.actors.release_python_bot())

    # ── Test seam ───────────────────────────────────────────────────
    @classmethod
    def for_test(  # ruff:ignore[too-many-arguments] -- a construction seam is wide by nature: it replaces a per-test DI record plus direct field pokes
        cls,
        cfg: ArbitrageConfig,
        *,
        actors: ResolvedSessionActors,
        dispatcher: Dispatcher,
        sim_ctx: SimulateContext | None = None,
        settlement_active: bool = True,
        readiness: StrategyReadinessView | None = None,
        relay_posture: RelayPosture | None = None,
        session_watch: SessionWatch | None = None,
        install_sigint: bool = False,
    ) -> Session:
        """Build a started session directly over injected collaborators.

        The one construction seam for the cockpit tests: it assembles the frozen
        boot payload ``start()`` would build (actors, dispatcher, sim context,
        settlement arm, posture) without the boot I/O, so a test supplies only
        the collaborators its facet exercises instead of a 13-field DI record.

        Args:
            cfg: The session's typed config.
            actors: The resolved collaborators (the standard fakes, or the real
                production builders).
            dispatcher: The session's dispatch state (its ``current_block`` IS
                the session's block clock).
            sim_ctx: The sim context (``None`` for non-Alloy providers).
            settlement_active: The resolved settlement-arm disposition.
            readiness: The resolved readiness view (the run ritual reads it for
                the hosted-arm facet set).
            relay_posture: The relay posture to broadcast through (``None`` =
                no-relay posture).
            session_watch: The end-state owner to use (``None`` = a fresh one).
            install_sigint: Whether to bind the SIGINT handler.

        Returns:
            A session in the ``Started`` phase.

        """
        session = cls(cfg=cfg, phase=SessionPhase.STARTED, install_sigint=install_sigint)
        session.boot = SessionBoot(
            actors=actors,
            dispatcher=dispatcher,
            sim_ctx=sim_ctx,
            readiness=readiness,
            settlement_active=settlement_active,
            relay_posture=relay_posture,
        )
        if session_watch is not None:
            session.session_watch = session_watch
        session._install_sigint_handler()
        return session

    # ── Settlement arm + engine stop + SIGINT ───────────────────────
    def _resolve_settlement_arm(self, readiness: StrategyReadinessView) -> bool:
        """Resolve the settlement arm once, before the run ritual reads it.

        The injected flag (test/probe DI) wins; otherwise the readiness view the
        posture gate already walked owns the answer — the same facet activation
        the gate used, so the arm never disagrees with the fleet. This is the
        one resolved fact the posture minter and run()'s dispositions consume.

        Args:
            readiness: The readiness view the gate resolved for this boot.

        Returns:
            The resolved settlement-arm disposition.

        """
        if self.injected.settlement_arm is not None:
            return self.injected.settlement_arm
        return bool(readiness.settlement_active)

    def _stop_engine(self) -> None:
        """Close the engine — the ONE entrypoint (``shutdown()`` + SIGINT funnel here).

        Mirrors the Rust ``close()`` contract: total from every pose, idempotent,
        and shared, so a second call joins the one teardown and reads the same
        report. A session that never completed a boot holds no engine, so the
        total case is the absent payload.
        """
        boot = self.boot
        if boot is not None:
            _close_engine(boot.actors)

    def _install_sigint_handler(self) -> None:
        """Hand the session's stop funnel to the process-signal guard.

        The binding policy stays at this call site: only a session that installs
        the handler, and only once the boot payload holds the engine it stops. The
        disposition the handler replaces, its idempotence, and its restore are the
        guard's (:class:`~degenbot.runner._session_signals.SignalGuard`).
        """
        if not self.install_sigint:
            return
        self.signals.install(self._stop_engine)

    def _handle_sigint(self, _signum: int, _frame: object) -> None:
        """Stop the pump through the one funnel the instant SIGINT arrives.

        Bound (not a closure) so the funnel is a named, testable seam. Fires
        even while the main thread is blocked in a long engine call that
        releases the GIL, then re-raises ``KeyboardInterrupt`` so the awaiting
        coroutine unwinds through ``close()`` -> ``shutdown()`` (idempotent).

        Args:
            _signum: The signal number (unused).
            _frame: The interrupted frame (unused).

        """
        self.signals.handle(_signum, _frame)

    def _restore_sigint_handler(self) -> None:
        """Restore the SIGINT handler ``start()`` replaced (a no-op when unbound)."""
        self.signals.restore()
