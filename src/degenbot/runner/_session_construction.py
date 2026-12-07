"""A session's construction records: the optional inputs and their one resolution.

The chain has four stages and one direction:

``InjectedActors`` -> ``SessionConstructionGate`` -> ``ResolvedSessionActors``
-> ``SessionBoot``

:class:`InjectedActors` is the ONLY record whose seams may be ``None`` (a seam
left unset is built from the typed config, a seam set is adopted verbatim), and
:meth:`ResolvedSessionActors.build` is its one conversion. The gate sits between
them because the boot resolves readiness/endpoint FIRST: building the actor
record builds the engine, and the engine's construction IS facet registration,
so a fleet the gate refuses must leave no engine behind. Holding the gate's
resolvers apart from the record is what lets it refuse before any actor exists,
and the record then adopts the very resolvers the boot walked.

The records live here rather than in :mod:`~degenbot.runner.session` because
their questions need no coordination state: given (config, inputs, gate) the
answer is a value, and nothing about it depends on a running session. The
construction mechanics themselves are :mod:`~degenbot.runner._actors`; this
module owns the records and the one conversion between them.
"""

from __future__ import annotations

import asyncio
from dataclasses import dataclass, replace
from typing import TYPE_CHECKING, Any, Self

from degenbot.arbitrage.engine_registry import EngineRegistry
from degenbot.dispatch import ProbeExecutor, quote_execution_probe
from degenbot.runner._actors import build_async_w3, build_bot
from degenbot.runner._consume import consume_result_batches
from degenbot.runner._sim_submit import (
    ExecutorInputs,
    ProbeCapital,
    build_executor_for,
    build_probe_executor,
    build_session_consumer,
)
from degenbot.runner.build_paths import build_paths
from degenbot.strategy import settlement_broadcast_endpoints, validate_strategy_readiness

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Coroutine

    from degenbot import Bot
    from degenbot.dispatch import Dispatcher, SimulateContext
    from degenbot.provider import AsyncAlloyProvider
    from degenbot.runner._relay_posture import RelayPosture
    from degenbot.runner.config import ArbitrageConfig
    from degenbot.runner.session import Session
    from degenbot.strategy import StrategyReadinessView


type _ProbeQuote = Callable[..., Awaitable[Any]]
type _ProbeExecutorFactory = Callable[[Session, ProbeCapital], ProbeExecutor]
type _PathBuilder = Callable[..., Awaitable[None]]
type _Consumer = Callable[..., Coroutine[Any, Any, None]]
type _ConsumerFactory = Callable[..., Any]
type _Scheduler = Callable[[Coroutine[Any, Any, None]], asyncio.Task[Any]]
type _PipelineFactory = Callable[[Session], Any]


def _pick(injected: Any, production: Any) -> Any:
    """Answer the injected seam when one is set, else the production default.

    Args:
        injected: The injected value (``None`` = no injection).
        production: The production default.

    Returns:
        The seam the actor record carries.

    """
    return production if injected is None else injected


def build_session_probe_executor(session: Session, capital: ProbeCapital) -> ProbeExecutor:
    """Construct the session's probe executor for ONE capital posture.

    The probe construction's production default: the sim half of the session
    executor's, over the inputs the session resolves, with the posture stated in
    ONE place (:data:`ProbeCapital`).

    Args:
        session: The session whose handles the probe is built over.
        capital: The ONE capital posture this executor assumes.

    Returns:
        The constructed probe executor.

    """
    return build_probe_executor(replace(ExecutorInputs.from_session(session), capital=capital))


@dataclass(frozen=True)
class InjectedActors:
    """The session's optional construction inputs (``None`` = resolved from cfg).

    This is the ONLY record whose seams may be ``None``: a seam left unset is
    built from the typed config, a seam set is adopted verbatim. Its one
    conversion is :meth:`ResolvedSessionActors.build`, which answers the one
    :class:`ResolvedSessionActors` record the session carries; the two records
    are deliberately distinct (optional inputs, required runtime shape) and
    nothing else holds either of them.
    """

    bot: Bot | None = None
    engine_registry: EngineRegistry | None = None
    async_w3: AsyncAlloyProvider | None = None
    path_builder: _PathBuilder | None = None
    consumer: _Consumer | None = None
    #: Factory for the session's sim/submit pipeline (``None`` = the production
    #: :class:`~degenbot.dispatch.BatchExecutor`); tests inject a stub to
    #: observe the pipeline seam without the Rust sim path.
    pipeline_factory: _PipelineFactory | None = None
    #: Factory for the session's core event consumer (``None`` = the production
    #: :class:`~degenbot.dispatch.SessionConsumer` over the engine's hand-off);
    #: tests inject a stub so a fake engine needs no live session.
    consumer_factory: _ConsumerFactory | None = None
    #: Offline seam for the live activation gate: when set, the session's relay
    #: posture is this injected value (lifecycle tests pin a stub; production
    #: leaves it unset so the Rust readiness resolution owns the posture and the
    #: gate refuses an unsettled live boot).
    relay_posture: RelayPosture | None = None
    #: Forces the session's settlement-arm posture (None = derive from the
    #: readiness resolution). The run ritual reads this once at start():
    #: settlement off -> no path registration, no python-state trim, the active
    #: hosted arms (backrun drivers) enable around resume().
    settlement_arm: bool | None = None
    #: Factory for the activation-gate readiness resolution (None = the real
    #: ``validate_strategy_readiness``). A factory rather than a value so a test
    #: can express both the resolving gate and a raising refusal.
    readiness: Callable[[], StrategyReadinessView] | None = None
    #: Factory for the settlement broadcast endpoints (None = the real
    #: ``settlement_broadcast_endpoints``). The refusal rides the same
    #: ``ActivationGateRefused`` routing as the readiness gate.
    settlement_endpoints: Callable[[], list[str]] | None = None
    #: Offline seam for the engine-stop funnel (``shutdown()`` and the SIGINT
    #: handler both route through :meth:`Session._stop_engine`): when set, the
    #: funnel's stop is this injected callback; ``None`` (production) stops the
    #: real engine through the registry.
    stop_engine: Callable[[], None] | None = None
    #: The registration hand-off scheduler — the coroutine->task seam the run
    #: ritual consumes as DATA (the production default is
    #: ``asyncio.create_task``). There is no second registration mode to select:
    #: a deterministic test double drives the same hand-off inline.
    scheduler: _Scheduler = asyncio.create_task
    #: The probe's quote seam (None = the core's ``quote_execution_probe`` FFI
    #: leaf): the adapter names the engine, the provider, the path, the fixed
    #: input, and the block, and the seam answers the typed request.
    probe_quote: _ProbeQuote | None = None
    #: Factory for ONE probe executor per capital posture (None = the production
    #: sim-half construction). It takes the session and the posture, so a double
    #: observes the posture without a sim context to resolve inputs from.
    probe_executor_factory: _ProbeExecutorFactory | None = None


@dataclass(frozen=True)
class SessionConstructionGate:
    """The activation gate's resolved resolvers — settled before any actor exists.

    The boot resolves the gate FIRST, because building the actor record builds
    the engine and the engine's construction IS facet registration. Holding the
    resolvers apart from the record lets the gate refuse a fleet that no engine
    has registered yet.

    This is the gate's stage of the session's one construction, not a
    collaborator record: :meth:`from_injected` is the one home of the
    readiness/endpoint resolution, and :meth:`ResolvedSessionActors.build`
    adopts THIS instance's resolvers as the record's own, so the gate the boot
    walks and the record it later builds can never read different resolvers.
    """

    readiness: Callable[[], StrategyReadinessView]
    settlement_endpoints: Callable[[], list[str]]

    @classmethod
    def from_injected(cls, injected: InjectedActors) -> SessionConstructionGate:
        """Resolve the gate's two factories from the construction inputs.

        Args:
            injected: The session's construction inputs.

        Returns:
            The resolved activation gate.

        """
        return cls(
            readiness=_pick(injected.readiness, validate_strategy_readiness),
            settlement_endpoints=_pick(
                injected.settlement_endpoints, settlement_broadcast_endpoints
            ),
        )


@dataclass(frozen=True)
class ResolvedSessionActors:
    """A session's resolved collaborators — production or injected, one shape.

    THE one collaborator record a session carries: :meth:`build` is its only
    conversion from :class:`InjectedActors`, and no seam is re-resolved
    downstream. Every field is total except two genuine optionals: ``bot``
    becomes ``None`` once the post-registration trim releases the
    Python-companion actor (the Rust engine keeps its own ``Bot`` ref), and
    ``stop_engine`` is ``None`` when ``shutdown()`` closes the real engine.
    """

    bot: Bot | None
    engine_registry: EngineRegistry
    async_w3: AsyncAlloyProvider
    path_builder: _PathBuilder
    consumer: _Consumer
    consumer_factory: _ConsumerFactory
    scheduler: _Scheduler
    pipeline_factory: _PipelineFactory
    readiness: Callable[[], StrategyReadinessView]
    settlement_endpoints: Callable[[], list[str]]
    stop_engine: Callable[[], None] | None
    probe_quote: _ProbeQuote
    probe_executor_factory: _ProbeExecutorFactory

    @classmethod
    def build(
        cls,
        cfg: ArbitrageConfig,
        injected: InjectedActors,
        gate: SessionConstructionGate,
    ) -> Self | Awaitable[Self]:
        """Resolve a session's collaborators: injected values win, production fills.

        The ONE conversion from the optional construction inputs to the runtime
        record. The live trio (``bot`` / ``async_w3`` / ``engine_registry``) is
        built from ``cfg`` where the inputs leave it unset — opening the provider
        is the construction's one asynchronous step, so an injected provider
        makes the whole answer synchronous — and every other seam is adopted
        verbatim or answered by its production default. The gate's two resolvers
        are carried as the record's own, never re-derived.

        Args:
            cfg: The session's typed config (the fallback for an unset seam).
            injected: The session's construction inputs.
            gate: The resolved activation gate this boot walked.

        Returns:
            The resolved collaborator record, or the awaitable answering it when
            the provider must be built.

        """
        if injected.async_w3 is None:
            return cls._build_with_provider(cfg, injected, gate)
        return cls._assemble(cfg, injected, gate, async_w3=injected.async_w3)

    @classmethod
    async def _build_with_provider(
        cls,
        cfg: ArbitrageConfig,
        injected: InjectedActors,
        gate: SessionConstructionGate,
    ) -> Self:
        return cls._assemble(cfg, injected, gate, async_w3=await build_async_w3(cfg))

    @classmethod
    def _assemble(
        cls,
        cfg: ArbitrageConfig,
        injected: InjectedActors,
        gate: SessionConstructionGate,
        *,
        async_w3: AsyncAlloyProvider,
    ) -> Self:
        bot = injected.bot if injected.bot is not None else build_bot(cfg)
        engine_registry = (
            injected.engine_registry
            if injected.engine_registry is not None
            else EngineRegistry(bot=bot)
        )
        return cls(
            bot=bot,
            engine_registry=engine_registry,
            async_w3=async_w3,
            path_builder=_pick(injected.path_builder, build_paths),
            consumer=_pick(injected.consumer, consume_result_batches),
            consumer_factory=_pick(injected.consumer_factory, build_session_consumer),
            scheduler=injected.scheduler,
            pipeline_factory=_pick(injected.pipeline_factory, build_executor_for),
            readiness=gate.readiness,
            settlement_endpoints=gate.settlement_endpoints,
            stop_engine=injected.stop_engine,
            probe_quote=_pick(injected.probe_quote, quote_execution_probe),
            probe_executor_factory=_pick(
                injected.probe_executor_factory, build_session_probe_executor
            ),
        )

    def release_python_bot(self) -> Self:
        """Answer this record with its Python-companion bot ref released.

        The trim's one transition, and the record's only field move: every other
        seam is fixed for the session's life. The Rust engine keeps its own
        ``Bot`` ref, so dropping the Python handle is what lets the pool/token
        objects the trim released be collected.

        Returns:
            The record with ``bot`` released.

        """
        return replace(self, bot=None)


@dataclass(frozen=True)
class SessionBoot:
    """Everything one completed boot resolves, as ONE immutable payload.

    The session assigns this payload once, at the end of a boot that answered
    every question; a boot refused at any post-actor step assigns nothing and
    closes the engine it had already subscribed. Its presence is therefore the
    ONE post-start fact: it is ``None`` exactly while the session has never
    completed a boot (phase ``New``, or ``Closed`` reached without one), which is
    what every booted verb reads through
    :attr:`~degenbot.runner.session.Session.booted`.

    Two fields are genuine optionals: ``sim_ctx`` is ``None`` for a non-Alloy
    provider, and ``relay_posture`` is ``None`` for a backrun-only or dry-run
    boot. ``readiness`` is ``None`` only for a
    :meth:`~degenbot.runner.session.Session.for_test` session, which is built
    without one: the real boot resolves its readiness before it builds an engine.
    """

    actors: ResolvedSessionActors
    dispatcher: Dispatcher
    sim_ctx: SimulateContext | None
    readiness: StrategyReadinessView | None
    settlement_active: bool
    relay_posture: RelayPosture | None
