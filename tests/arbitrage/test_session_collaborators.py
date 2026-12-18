"""The session's ONE collaborator record: who holds what, and who holds it twice.

Characterization of the seam the consolidation has to keep, driven through the
shipped entry points (a real `BotRunner.start()` / `run()` over the fake actor
trio, and the production conversion itself):

- a started session carries the injected collaborators verbatim, and the
  production defaults answer the seams the inputs left unset;
- the record carries the activation gate's resolvers, never a re-derivation of
  them, so the gate the boot walks and the record it builds cannot disagree;
- a second registration (a re-entered `start()`) sees the one resolved record
  and resolves nothing twice;
- the resolution consumes the construction inputs, so the resolved record is the
  session's only holder of a collaborator - which is what makes the
  post-registration trim's bot release the real one.

The two records are deliberately distinct: `InjectedActors` is the only one
whose seams may be `None` (the optional construction inputs), and the resolved
record is the required runtime shape. The pins here are the ones that would
notice a second copy of that state reappearing.
"""

from __future__ import annotations

import asyncio
import inspect
from dataclasses import FrozenInstanceError, fields
from typing import Any

import pytest

from degenbot.runner import BotRunner
from degenbot.runner._consume import consume_result_batches
from degenbot.runner._session_construction import (
    InjectedActors,
    ResolvedSessionActors,
    SessionConstructionGate,
)
from degenbot.runner._sim_submit import build_executor_for, build_session_consumer
from degenbot.runner.build_paths import build_paths
from degenbot.runner.config import ArbitrageConfig
from degenbot.strategy import settlement_broadcast_endpoints, validate_strategy_readiness
from tests.fakes.bot import FakeBot
from tests.fakes.engine import FakeEngineRegistry
from tests.fakes.runner_pipelines import StubPipeline, fake_session_consumer
from tests.helpers import verdict_probe as probe
from tests.helpers.boot_actors import (
    FakeAsyncW3,
    FakeBootReadiness,
    inline_registration_scheduler,
    noop_coro,
    quiet_report_coro,
)
from tests.helpers.rpc_env import rpc_env_autouse  # ruff: ignore[unused-import] - registers the autouse fixture

OPERATOR_ADDRESS = "0x9C56a29c7231974c269E24F9FB3c29203039089E"
OPERATOR_PRIVATE_KEY = "0x" + "a" * 64
EXECUTOR_ADDRESS = "0x543C7eF4F2368a9411c94A055e7236E6Dc6f99D5"


def _cfg() -> ArbitrageConfig:
    """The standard offline cockpit config (no endpoint is ever dialled)."""
    return ArbitrageConfig.build(
        live=True,
        permutation=None,
        values=probe.hypothetical_values({
            "OPERATOR_ADDRESS": OPERATOR_ADDRESS,
            "OPERATOR_PRIVATE_KEY": OPERATOR_PRIVATE_KEY,
            "EXECUTOR_CONTRACT_ADDRESS": EXECUTOR_ADDRESS,
        }),
    )


def _relay_endpoints() -> list[str]:
    return ["http://relay-a"]


def _readiness() -> FakeBootReadiness:
    return FakeBootReadiness(settlement_active=False)


def _settlement_readiness() -> FakeBootReadiness:
    return FakeBootReadiness(settlement_active=True)


def _noop_builder(**kwargs: Any) -> Any:
    return noop_coro()


def _quiet_consumer(*args: Any, **kwargs: Any) -> Any:
    return quiet_report_coro()


def _runner(
    *,
    bot: Any = None,
    engine_registry: Any = None,
    async_w3: Any = None,
    path_builder: Any = None,
    readiness: Any = None,
    settlement_arm: bool = False,
) -> tuple[BotRunner, InjectedActors]:
    """A real runner on an explicit actor trio, plus the inputs it was handed."""
    injected = InjectedActors(
        bot=FakeBot() if bot is None else bot,
        engine_registry=FakeEngineRegistry(backfill_target=12_000)
        if engine_registry is None
        else engine_registry,
        async_w3=FakeAsyncW3() if async_w3 is None else async_w3,
        path_builder=_noop_builder if path_builder is None else path_builder,
        consumer=_quiet_consumer,
        consumer_factory=fake_session_consumer,
        pipeline_factory=StubPipeline,
        scheduler=inline_registration_scheduler,
        settlement_arm=settlement_arm,
        readiness=_readiness if readiness is None else readiness,
        settlement_endpoints=_relay_endpoints,
    )
    return BotRunner(_cfg(), actors=injected, install_sigint=False), injected


async def test_a_started_session_carries_the_injected_collaborators_verbatim() -> None:
    bot = FakeBot()
    engine_registry = FakeEngineRegistry(backfill_target=12_000)
    async_w3 = FakeAsyncW3()
    path_builder = _noop_builder

    def readiness() -> FakeBootReadiness:
        return FakeBootReadiness(settlement_active=False)

    runner, _injected = _runner(
        bot=bot,
        engine_registry=engine_registry,
        async_w3=async_w3,
        path_builder=path_builder,
        readiness=readiness,
    )

    await runner.start()

    actors = runner.session.actors
    assert actors is not None
    assert actors.bot is bot
    assert actors.engine_registry is engine_registry
    assert actors.async_w3 is async_w3
    assert actors.path_builder is path_builder
    assert actors.consumer is _quiet_consumer
    assert actors.consumer_factory is fake_session_consumer
    assert actors.pipeline_factory is StubPipeline
    assert actors.scheduler is inline_registration_scheduler
    assert actors.readiness is readiness
    assert actors.settlement_endpoints is _relay_endpoints


def test_the_conversion_answers_the_production_defaults_for_unset_seams() -> None:
    """The 'injected or from cfg' rule has one home: the conversion.

    Driven over an injected trio so the conversion is synchronous (its only
    asynchronous step is opening the production provider), every remaining seam
    answers its production default - which is why no downstream reader needs a
    second fallback of its own.
    """
    injected = InjectedActors(
        bot=FakeBot(),
        engine_registry=FakeEngineRegistry(backfill_target=12_000),
        async_w3=FakeAsyncW3(),
    )

    built = ResolvedSessionActors.build(
        _cfg(), injected, SessionConstructionGate.from_injected(injected)
    )

    assert not inspect.isawaitable(built), "an injected trio makes the conversion synchronous"
    assert built.path_builder is build_paths
    assert built.consumer is consume_result_batches
    assert built.consumer_factory is build_session_consumer
    assert built.pipeline_factory is build_executor_for
    assert built.readiness is validate_strategy_readiness
    assert built.settlement_endpoints is settlement_broadcast_endpoints
    assert built.scheduler is asyncio.create_task


async def test_the_record_carries_the_gate_the_boot_walked() -> None:
    """The boot's gate and the record's resolvers are ONE resolution.

    The gate is a stage, not a second copy: the record adopts the gate's
    resolvers instead of re-deriving them, so a boot can never admit a fleet
    through one resolver and run on another.
    """
    runner, injected = _runner()

    await runner.start()

    gate = SessionConstructionGate.from_injected(injected)
    actors = runner.session.actors
    assert actors is not None
    assert actors.readiness is gate.readiness
    assert actors.settlement_endpoints is gate.settlement_endpoints


async def test_a_second_start_sees_the_one_resolved_record() -> None:
    """The phase machine owns the registration: a re-entered start() is a no-op.

    A second registration resolves nothing, builds no second engine, and leaves
    the session on the record the first one resolved.
    """
    resolutions: list[FakeBootReadiness] = []

    def readiness() -> FakeBootReadiness:
        view = FakeBootReadiness(settlement_active=False)
        resolutions.append(view)
        return view

    runner, _injected = _runner(readiness=readiness)
    await runner.start()
    first = runner.session.actors

    await runner.start()

    assert runner.session.actors is first
    assert len(resolutions) == 1, "a second registration must resolve nothing twice"


async def test_the_resolution_consumes_the_construction_inputs() -> None:
    """The resolved record is the session's ONLY holder of a collaborator.

    A session that kept the construction inputs would hold a second copy of the
    same collaborators - a copy the post-registration trim does not reach, so
    the trim would report a released bot while the session still pinned it.
    """
    runner, injected = _runner()
    assert runner.session.injected is injected

    await runner.start()

    assert runner.session.injected == InjectedActors(), (
        "the resolution consumed its inputs; nothing but the resolved record holds "
        "a collaborator for the session's life"
    )
    assert runner.session.injected.bot is None


async def test_the_trim_releases_the_injected_bot_from_every_holder() -> None:
    """The trim's bot release is the real one, injected bot or not.

    The trim nulls the record's ``bot`` (the Rust engine keeps its own ref) and
    the record's release is what the trim's doc claims it is - the LAST Python
    ref. A construction-inputs copy left on the session would make that claim
    false, so this pin names the winner: the resolved record owns the
    collaborator.
    """
    bot = FakeBot()
    runner, _injected = _runner(
        bot=bot,
        readiness=_settlement_readiness,
        settlement_arm=True,
    )
    await runner.start()

    await runner.run()

    session = runner.session
    assert session.actors is not None
    assert session.actors.bot is None
    assert bot.released is True
    assert session.injected.bot is None, "no second holder may survive the trim"


def test_the_resolved_record_carries_no_optional_seam() -> None:
    """The runtime shape is total: only two fields are genuinely optional.

    ``bot`` is the trim's released handle and ``close_snapshot_tx`` is the typed
    optional snapshot-tx handle the trim calls before releasing the bot; every
    other seam is resolved. An optional seam here would be an opportunity for a
    downstream fallback to re-resolve the rule the conversion already owns.
    """
    optional = {field.name for field in fields(ResolvedSessionActors) if "None" in str(field.type)}

    assert optional == {"bot", "close_snapshot_tx"}


def test_the_records_are_immutable_and_one_move_exists() -> None:
    """Both records are frozen, and the release is a re-answer, not a mutation.

    A frozen record is what makes the conversion the ONLY write into the
    collaborators: no reader can rewrite a resolved seam in place, so the
    record the boot adopted and the record the session runs on cannot drift.
    The single permitted field move is the trim's bot release, which answers a
    new record and leaves the caller's untouched.
    """
    injected = InjectedActors(
        bot=FakeBot(),
        engine_registry=FakeEngineRegistry(backfill_target=12_000),
        async_w3=FakeAsyncW3(),
    )
    built = ResolvedSessionActors.build(
        _cfg(), injected, SessionConstructionGate.from_injected(injected)
    )

    with pytest.raises(FrozenInstanceError):
        built.bot = None  # type: ignore[misc]
    with pytest.raises(FrozenInstanceError):
        injected.bot = None  # type: ignore[misc]

    released = built.release_python_bot()
    assert released.bot is None
    assert built.bot is not None, "the release answers a new record"
    assert released.scheduler is built.scheduler
