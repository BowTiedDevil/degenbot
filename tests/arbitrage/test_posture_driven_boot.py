"""Posture-driven boot (case B): the runner runs only the activated facets.

The hosted Python process is settlement-shaped (build_paths -> sims -> submit
arm), but the operator's config owns which facets run: with the settlement
facet off, the runner boots the same engine, enables the active hosted arms
(the backrun drivers resume() starts), and NEVER registers paths or trims
python state. An all-inactive fleet refuses at the posture gate.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

import pytest

from degenbot.runner import ActivationGateRefused
from degenbot.runner.config import ArbitrageConfig
from degenbot.strategy import validate_strategy_readiness
from tests.helpers import verdict_probe as probe
from tests.helpers.boot_actors import FakeBootReadiness, boot_runner, noop_coro
from tests.helpers.rpc_env import rpc_env_autouse  # ruff: ignore[unused-import] — registers the autouse fixture
from tests.helpers.sigint import restore_sigint_autouse  # ruff: ignore[unused-import] — registers the autouse fixture

if TYPE_CHECKING:
    from degenbot.runner import BotRunner


def _runner(
    path_builder,
    *,
    settlement_arm: bool = False,
    readiness=None,
    settlement_endpoints=None,
) -> BotRunner:
    cfg = ArbitrageConfig.build(
        live=True,
        permutation=None,
        values=probe.hypothetical_values({
            "OPERATOR_ADDRESS": "0x9C56a29c7231974c269E24F9FB3c29203039089E",
            "OPERATOR_PRIVATE_KEY": "0x" + "a" * 64,
            "EXECUTOR_CONTRACT_ADDRESS": "0x543C7eF4F2368a9411c94A055e7236E6Dc6f99D5",
        }),
    )
    return boot_runner(
        cfg,
        path_builder=path_builder,
        settlement_arm=settlement_arm,
        readiness=readiness,
        settlement_endpoints=settlement_endpoints,
    )


async def test_a_backrun_only_boot_never_builds_paths() -> None:
    events: list[str] = []

    def _builder(**kwargs):
        events.append("path_builder")

    session = _runner(_builder)
    await session.start()
    await session.run()

    assert "path_builder" not in events, (
        "a settlement-deactivated boot must not register settlement paths"
    )


async def test_a_backrun_only_boot_does_not_trim_python_state() -> None:
    session = _runner(lambda **kw: None)
    await session.start()
    await session.run()
    assert session.session.actors is not None
    bot = session.session.actors.bot
    assert bot is not None
    assert not bot.released, "with no settlement registration there is no hot-loop trim"


async def test_a_backrun_only_boot_enables_the_active_hosted_arms() -> None:
    """resume() starts hosted loops only for facets the operator ENABLED, so
    the runner enables every facet the readiness resolution reports active.
    The expectation derives from that resolution, not from pinned ambient
    state."""
    session = _runner(lambda **kw: None)
    await session.start()
    await session.run()

    readiness = validate_strategy_readiness()
    expected_facets = list(readiness.active_backrun_facets)
    assert session.session.actors is not None
    engine = session.session.actors.engine_registry.engine
    assert engine.resume_facets == expected_facets, "resume() must receive the active hosted arms"
    records = {name: state for name, state, _halt in engine.strategies()}
    active_facets = set(expected_facets)
    for facet in ("mevblocker_backrun", "txpool_backrun"):
        assert records[facet] == ("enabled" if facet in active_facets else "registered"), (
            f"{facet}: admission must follow strategy.{facet}.active"
        )
    # The settlement arm's engine state is advisory for its pump arm; it is
    # never gated through enable_strategy.
    assert records["settlement"] == "registered"


async def test_a_settlement_active_boot_hosts_no_backrun_arms() -> None:
    """A settlement-active boot passes NO hosted arms to resume, even when a
    backrun facet is also active: the settlement arm is this runner's arm, so
    the enabled-facet set is the settlement facet alone — enabled through the
    host gate, which is what boots its pump-session driver loop."""
    session = _runner(
        lambda **kw: noop_coro(),
        settlement_arm=True,
        readiness=lambda: FakeBootReadiness(settlement_active=True),
        settlement_endpoints=lambda: ["http://relay-a"],
    )
    await session.start()
    await session.run()

    assert session.session.actors is not None
    engine = session.session.actors.engine_registry.engine
    assert engine.resume_facets == ["settlement"], (
        "a settlement-active boot hosts no backrun lane; it enables the settlement "
        "facet whose loop is the pump session's lifetime"
    )
    records = {name: state for name, state, _halt in engine.strategies()}
    assert records["mevblocker_backrun"] == "registered"
    assert records["txpool_backrun"] == "registered"
    assert records["settlement"] != "registered", (
        "the settlement facet is admitted, so its record leaves the registered pose"
    )


class TestActivationPrecedesRegistration:
    """The gate resolves BEFORE the actor record builds.

    Building the actor record builds the engine, and the engine's construction
    IS facet registration (the boot's facet table reads
    ``strategy.<facet>.active``). A refused boot therefore leaves no engine, no
    arm, and no posture behind: a session that never ran reports nothing active,
    so its status is the state it actually reached.
    """

    async def test_a_readiness_refusal_leaves_no_actors_resolved(self) -> None:
        def readiness() -> Any:
            msg = "no strategy facet is active: activate one"
            raise ValueError(msg)

        def settlement_endpoints() -> list[str]:
            pytest.fail("a refused fleet consulted the settlement endpoints")

        session = _runner(
            lambda **kw: None,
            readiness=readiness,
            settlement_endpoints=settlement_endpoints,
        ).session

        with pytest.raises(ActivationGateRefused, match="no strategy facet is active"):
            await session.start()

        assert session.actors is None, (
            "the refused boot never built the actor record, so no engine registered a facet"
        )
        assert session.readiness is None
        assert session.settlement_active is False
        assert session.relay_posture is None

    async def test_an_endpointless_active_arm_refuses_before_the_actors_resolve(self) -> None:
        """An activated settlement arm with no settled endpoints is the gate's
        refusal, landed before any engine exists — the arm that cannot settle is
        never registered configured, and the refused boot reports no posture."""

        def settlement_endpoints() -> list[str]:
            msg = 'strategy "settlement" is active but its endpoint set is empty'
            raise ValueError(msg)

        session = _runner(
            lambda **kw: noop_coro(),
            settlement_arm=True,
            readiness=lambda: FakeBootReadiness(settlement_active=True),
            settlement_endpoints=settlement_endpoints,
        ).session

        with pytest.raises(ActivationGateRefused, match="endpoint set is empty"):
            await session.start()

        assert session.actors is None
        assert session.readiness is None
        assert session.settlement_active is False
        assert session.relay_posture is None
