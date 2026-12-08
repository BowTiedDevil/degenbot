"""The cockpit's one test construction seam.

:meth:`~degenbot.runner.session.Session.for_test` builds a started session
directly over injected collaborators; this module supplies the standard fake
posture every cockpit test shares, so a test names only the facet it exercises
instead of repeating a thirteen-seam actor list. The record it hands the seam
is the production :class:`~degenbot.runner._session_construction.ResolvedSessionActors`, so a
test exercises the same record shape a boot resolves.

The doubles here are the FIXTURE (bot / engine registry / provider / dispatch
state / consumer / builder / scheduler); the subject of a test stays its own
fake, passed as an override.
"""

from __future__ import annotations

import inspect
from dataclasses import dataclass, field
from typing import TYPE_CHECKING, Any, cast

from degenbot.runner._relay_posture import RelayPosture
from degenbot.runner._session_construction import (
    InjectedActors,
    ResolvedSessionActors,
    SessionConstructionGate,
)
from degenbot.runner.config import ArbitrageConfig, RpcCascadeOverrides
from degenbot.runner.session import Session
from tests.fakes.bot import FakeBot
from tests.fakes.engine import FakeEngineRegistry
from tests.fakes.runner_pipelines import StubPipeline, fake_session_consumer
from tests.helpers import verdict_probe as probe
from tests.helpers.boot_actors import (
    FakeAsyncW3,
    inline_registration_scheduler,
    noop_coro,
    quiet_report_coro,
)

if TYPE_CHECKING:
    from degenbot.runner._session_watch import SessionWatch

NODE = "ws://localhost:8546"
OPERATOR_ADDRESS = "0x9C56a29c7231974c269E24F9FB3c29203039089E"
OPERATOR_PRIVATE_KEY = "0x" + "a" * 64
EXECUTOR_ADDRESS = "0x543C7eF4F2368a9411c94A055e7236E6Dc6f99D5"

#: The offline relay posture every cockpit test broadcasts through.
OFFLINE_RELAY = RelayPosture(relay_urls=["http://offline-test.relay"])


def offline_cfg(
    *,
    live: bool = True,
    env: dict[str, str] | None = None,
) -> ArbitrageConfig:
    """Build the standard offline cockpit config.

    The session tests inject fakes for the actor trio, so the node URI is never
    connected — it only has to be *present* so ``ArbitrageConfig.build``
    answers. It arrives through the explicit override layer, because the
    installed config reads the environment at FFI module init, long before a
    test could set it.

    The identity keys are declared config (``driver.*``), so they travel in the
    env layer of the hypothetical resolution this helper asks for — the
    installed verdict read the process environment at FFI module init, long
    before a test could set it.

    Args:
        live: Whether the config is a live (signing) stance.
        env: Extra identity env values overriding the standard operator keys.

    Returns:
        The built config.

    """
    identity = {
        "OPERATOR_ADDRESS": OPERATOR_ADDRESS,
        "OPERATOR_PRIVATE_KEY": OPERATOR_PRIVATE_KEY,
        "EXECUTOR_CONTRACT_ADDRESS": EXECUTOR_ADDRESS,
    }
    identity.update(env or {})
    return ArbitrageConfig.build(
        live=live,
        permutation=None,
        rpc=RpcCascadeOverrides(chain_id=1, node=NODE),
        values=probe.hypothetical_values(identity),
    )


class FakeDispatcher:
    """The dispatcher-clock surface the block loop and the dispatch leaf touch."""

    def __init__(self, current_block: int = 12_345) -> None:
        self.current_block = current_block
        self.block_times: list[tuple[int, int]] = []

    def record_block_time(self, block_number: int, block_timestamp: int) -> None:
        self.block_times.append((block_number, block_timestamp))

    def block_time_count(self) -> int:
        return len(self.block_times)

    def block_times_oldest(self) -> tuple[int, int]:  # pragma: no cover - gate off
        return (0, 0)

    def advance_block(self, block_number: int) -> None:
        self.current_block = block_number

    def discard_path(self, path_id: int) -> None:
        pass

    def block_timestamp_for(self, block_number: int) -> int | None:
        return 1_700_000_000


@dataclass(frozen=True)
class FakeReadiness:
    """The readiness-view double the run ritual reads for its hosted-arm set."""

    active_backrun_facets: list[str] = field(default_factory=list)
    settlement_active: bool = True


def noop_consumer(*args: Any, **kwargs: Any) -> Any:
    """The drain-adapter double: a coroutine answering the typed quiet-end
    report and ending the main loop immediately."""
    return quiet_report_coro()


def noop_builder(**kwargs: Any) -> Any:
    """The path-builder double: a coroutine that completes without doing work."""
    return noop_coro()


def injected_test_actors(**overrides: Any) -> InjectedActors:
    """Build the standard fake DI record; per-test kwargs win over defaults.

    This is the seam for a test that drives the PRODUCTION start path (the boot
    gate, the posture mint, the actor resolution) over fakes — the frozen
    record a real ``BotRunner`` receives.

    Args:
        **overrides: The seams the test replaces (the subject fakes).

    Returns:
        The frozen DI record.

    """
    injected: dict[str, Any] = {
        "bot": FakeBot(),
        "engine_registry": FakeEngineRegistry(),
        "async_w3": FakeAsyncW3(),
        "path_builder": noop_builder,
        "consumer": noop_consumer,
        "consumer_factory": fake_session_consumer,
        "pipeline_factory": StubPipeline,
        "scheduler": inline_registration_scheduler,
        "relay_posture": OFFLINE_RELAY,
        "settlement_endpoints": lambda: ["http://relay-a"],
        "readiness": FakeReadiness,
    }
    injected.update(overrides)
    return InjectedActors(**injected)


def resolved_test_actors(cfg: ArbitrageConfig, **overrides: Any) -> ResolvedSessionActors:
    """Build the standard resolved actor record (a for_test session's collaborators).

    The record comes through the production conversion, so a test exercises the
    one shape a boot resolves; the injected trio makes that conversion
    synchronous (opening the production provider is its only asynchronous step).

    Args:
        cfg: The typed config the conversion falls back to for an unset seam.
        **overrides: The seams the test replaces (the subject fakes).

    Returns:
        The resolved actor record.

    """
    injected = injected_test_actors(**overrides)
    built = ResolvedSessionActors.build(
        cfg, injected, SessionConstructionGate.from_injected(injected)
    )
    assert not inspect.isawaitable(built), "the injected trio makes the conversion synchronous"
    return cast("ResolvedSessionActors", built)


def session_for_test(
    *,
    cfg: ArbitrageConfig | None = None,
    dispatcher: Any = None,
    sim_ctx: Any = None,
    settlement_active: bool = True,
    readiness: Any = None,
    relay_posture: Any = OFFLINE_RELAY,
    session_watch: SessionWatch | None = None,
    install_sigint: bool = False,
    **actor_overrides: Any,
) -> Session:
    """Build the standard started session; per-test kwargs win over defaults.

    Args:
        cfg: The typed config (``None`` = :func:`offline_cfg`).
        dispatcher: The dispatch state (``None`` = a clock at 12 345); its
            ``current_block`` IS the session's block clock.
        sim_ctx: The sim context (``None`` = none, i.e. a non-Alloy provider).
        settlement_active: The resolved settlement-arm disposition.
        readiness: The readiness view the run ritual reads.
        relay_posture: The relay posture (``None`` = no-relay posture).
        session_watch: The end-state owner to use (``None`` = a fresh one).
        install_sigint: Whether the session binds the SIGINT handler.
        **actor_overrides: The collaborator seams the test replaces.

    Returns:
        The started session.

    """
    resolved_cfg = cfg if cfg is not None else offline_cfg()
    resolved_dispatcher = dispatcher if dispatcher is not None else FakeDispatcher()
    return Session.for_test(
        resolved_cfg,
        actors=resolved_test_actors(resolved_cfg, **actor_overrides),
        dispatcher=resolved_dispatcher,
        sim_ctx=sim_ctx,
        settlement_active=settlement_active,
        readiness=readiness if readiness is not None else FakeReadiness(),
        relay_posture=relay_posture,
        session_watch=session_watch,
        install_sigint=install_sigint,
    )
