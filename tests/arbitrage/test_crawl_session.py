"""The engine crawl session is the trim-proof operator identity.

``BotRunner.run()`` trims main-loop Python state (``release_python_state()`` +
``drop_bot()``, so ``actors.bot`` becomes ``None``). The operator surface —
``enqueue_path`` / ``trigger_discovery`` — must keep working after that trim:
the identity it routes through is the engine's booted crawl session, parked on
the registration-owned :class:`~degenbot.runner.build_paths.ConstructionContext`
that the trim never severs.
"""

from __future__ import annotations

import importlib
import logging
from dataclasses import dataclass
from typing import Any

import pytest

from degenbot.exceptions import DegenbotValueError
from degenbot.runner.build_paths import ConstructionContext, _consume
from tests.helpers.session import session_for_test


@dataclass
class _FakeCrawlSession:
    """The engine session's operator surface, recorded."""

    enqueued: list[tuple[Any, list[bool] | None]] = None  # type: ignore[assignment]
    sweeps: list[int | None] = None  # type: ignore[assignment]

    def __post_init__(self) -> None:
        self.enqueued = []
        self.sweeps = []

    async def enqueue_path(
        self, path: Any, directions: list[bool] | None = None
    ) -> tuple[int, int]:
        self.enqueued.append((path, directions))
        return (7, 42)

    async def trigger_discovery(self, bound: int | None = None) -> int:
        self.sweeps.append(bound)
        return 3


def _context(session: Any) -> ConstructionContext:
    return ConstructionContext(
        bot=None,  # type: ignore[arg-type]  # the trim drops the Python bot ref
        chain_id=1,
        database_path=None,  # type: ignore[arg-type]
        construction_route=None,  # type: ignore[arg-type]
        session=session,
    )


@pytest.mark.asyncio
async def test_the_operator_surface_survives_the_main_loop_trim() -> None:
    """After the trim, enqueue_path / trigger_discovery still reach the engine."""
    crawl = _FakeCrawlSession()
    session = session_for_test()
    # The ritual drives the session into its running phase (the operator
    # surface's precondition); the crawl session is what build_paths parks.
    await session.run()
    session.registration_context = _context(crawl)

    # The trim: the Python-companion bot ref the actors carried is gone.
    session.drop_bot()
    assert session.actors is not None
    assert session.actors.bot is None

    steps = [("0x" + "11" * 20, 1, None)]
    assert await session.enqueue_path(steps, directions=[True]) == (7, 42)
    assert crawl.enqueued == [(steps, [True])]
    assert await session.trigger_discovery(bound=5) == 3
    assert crawl.sweeps == [5]


class _ScriptedCrawl:
    """A crawl session whose receipt stream, fold, and render are scripted.

    `advance` makes the fold keep up with the stream (one created registration per
    receipt); without it the fold is FROZEN — what a consumer sees when it is
    still draining a burst the engine has already finished folding.
    """

    def __init__(
        self,
        receipts: list[dict[str, Any]],
        summary: dict[str, Any],
        *,
        advance: bool = False,
    ) -> None:
        self._receipts = receipts
        self._summary = summary
        self._advance = advance
        self._registered = 0

    async def receipts(self) -> Any:
        for receipt in self._receipts:
            if self._advance and receipt["path_id"] is not None:
                self._registered += 1
            yield receipt

    def summary(self) -> dict[str, Any]:
        report = dict(self._summary)
        if self._advance:
            report["path_count"] = self._registered
        return report

    def progress_line(self) -> str:
        return "[build_paths] Progress: 1000 paths registered (terminal render)"

    def run_outcome(self) -> tuple[str, None]:
        return ("completed", None)


def _registered(path_id: int | None) -> dict[str, Any]:
    return {"seq": 0, "kind": "registered", "tag": None, "path_id": path_id}


def _anchor_lines(lines: list[str]) -> list[str]:
    return [line for line in lines if line.endswith("duplicates")]


def _kinded(kind: str, *, path_id: int | None = None, tag: str | None = None) -> dict[str, Any]:
    return {"seq": 0, "kind": kind, "tag": tag, "path_id": path_id}


#: The frozen fold the receipt-kind cases read: one created registration, so a
#: created registration's receipt crosses exactly one 1000-boundary.
_ONE_REGISTRATION: dict[str, Any] = {
    "path_count": 1000,
    "skip_count": 1,
    "token_filter_count": 0,
    "engine_reject_count": 1,
    "dup_count": 0,
    "register_fail_count": 0,
}


@pytest.fixture
def render_lines(caplog: pytest.LogCaptureFixture):
    """Return the rendered ``build_paths`` lines once a test has finished.

    The render path logs through ``degenbot.runner.build_paths.bot_logger``,
    which is the ``degenbot.logging`` package logger — its ``propagate`` is off
    (it feeds the console writer through the queue), so the root-attached caplog
    handler never sees those records. This attaches the same handler to that
    logger for the duration of the test: no module global is swapped and no
    logger implementation is stubbed.
    """
    logger = importlib.import_module("degenbot.runner.build_paths").bot_logger
    caplog.set_level(logging.INFO, logger=logger.name)
    logger.addHandler(caplog.handler)
    try:
        yield lambda: [
            record.getMessage() for record in caplog.records if record.name == logger.name
        ]
    finally:
        logger.removeHandler(caplog.handler)


def _craft_receipts() -> list[dict[str, Any]]:
    receipts: list[dict[str, Any]] = []
    for index in range(2500):
        receipts.append(_registered(1000 + index))
        if index % 8 == 0:
            receipts.append(_registered(None))
    return receipts


@pytest.mark.asyncio
async def test_a_drained_burst_prints_the_anchor_once(render_lines) -> None:
    """A lagging consumer drains a burst without reprinting the same line.

    The engine's fold has already absorbed every receipt it sent, so a burst this
    consumer is still draining reads ONE (unchanged) count for the whole burst.
    The anchor fires once per 1000-boundary the fold reaches — never once per
    receipt — and a duplicate (no path id) moves no counter and fires no
    anchor.
    """
    receipts = _craft_receipts()
    # The frozen fold: exactly what a drained burst sees after the crawl resolved.
    session = _ScriptedCrawl(
        receipts,
        {
            "path_count": 1000,
            "skip_count": 0,
            "token_filter_count": 0,
            "engine_reject_count": 0,
            "dup_count": 0,
            "register_fail_count": 0,
        },
    )
    await _consume(session, progress_interval_s=30.0)

    lines = render_lines()

    assert len(_anchor_lines(lines)) == 1, "a frozen fold prints its boundary once"
    cadence = [line for line in lines if "(terminal render)" in line]
    assert len(cadence) == 1, "the time-throttled cadence does not repeat inside one burst"


@pytest.mark.asyncio
async def test_a_live_crawl_prints_one_anchor_per_thousand(render_lines) -> None:
    """While the fold keeps up, the anchor keeps its per-1000 cadence."""
    session = _ScriptedCrawl(
        _craft_receipts(),
        {
            "skip_count": 0,
            "token_filter_count": 0,
            "engine_reject_count": 0,
            "dup_count": 0,
            "register_fail_count": 0,
        },
        advance=True,
    )
    await _consume(session, progress_interval_s=30.0)

    lines = render_lines()

    assert len(_anchor_lines(lines)) == 2, "2500 created registrations cross two boundaries"


@pytest.mark.asyncio
async def test_an_anchor_fires_when_a_drained_count_jumps_past_the_boundary(render_lines) -> None:
    """A drained fold that jumped past 1000 (e.g. 998 -> 1001) still prints the
    1000-boundary anchor once instead of skipping it on exact equality."""
    session = _ScriptedCrawl(
        [_registered(1001), _registered(1002)],
        {
            "path_count": 1001,
            "skip_count": 0,
            "token_filter_count": 0,
            "engine_reject_count": 0,
            "dup_count": 0,
            "register_fail_count": 0,
        },
    )
    await _consume(session, progress_interval_s=30.0)

    anchors = _anchor_lines(render_lines())
    assert len(anchors) == 1, "the crossed 1000-boundary prints exactly once"
    assert "1001 paths registered" in anchors[0]


@pytest.mark.asyncio
async def test_register_fail_announce_budget_is_local_to_the_consumer(render_lines) -> None:
    """The five-warning budget is counted from receipts, not the engine fold.

    A session whose summary lags the receipt stream (register_fail_count stays
    zero) still announces at most five failures, so a lagging fold can never
    turn the bound into an unbounded log.
    """
    receipts = [_kinded("register-fail", tag=f"fail-{index}") for index in range(8)]
    session = _ScriptedCrawl(receipts, {"register_fail_count": 0})

    await _consume(session, progress_interval_s=30.0)

    warnings = [line for line in render_lines() if "Path registration failed" in line]
    assert len(warnings) == 5, "the consumer announces exactly its five-failure budget"
    assert warnings[-1].endswith("fail-4")


@pytest.mark.asyncio
async def test_an_unknown_receipt_kind_refuses_loudly(render_lines) -> None:
    """A receipt kind the driver does not know is loud, never a silent drop.

    The core mints every receipt's kind from a closed vocabulary, so a kind that
    is not that vocabulary is wire drift: the cadence consumer must refuse it by
    name instead of falling through as if the receipt carried no kind at all.
    """
    session = _ScriptedCrawl([_kinded("skipped")], _ONE_REGISTRATION)

    with pytest.raises(DegenbotValueError, match="skipped"):
        await _consume(session, progress_interval_s=30.0)


@pytest.mark.asyncio
async def test_every_core_emitted_receipt_kind_is_decoded(render_lines) -> None:
    """Each of the core's five kinds has an arm, and the cap still latches.

    The stream carries one of each: `skip` and `reject` announce nothing (their
    counts are the fold's), `register-fail` announces once, a created
    registration crosses the anchor, and the cap stops the drain — the receipt
    behind the cap is never read.
    """
    session = _ScriptedCrawl(
        [
            _kinded("skip"),
            _kinded("reject"),
            _kinded("registered", path_id=1000),
            _kinded("register-fail", tag="build-v3:ConnectionError"),
            _kinded("cap", tag="path-cap"),
            _kinded("register-fail", tag="after-the-cap"),
        ],
        _ONE_REGISTRATION,
    )

    await _consume(session, progress_interval_s=30.0)

    lines = render_lines()

    assert [line for line in lines if "Path registration failed" in line] == [
        "Path registration failed: build-v3:ConnectionError"
    ], "one bounded warning per register-fail, and none from behind the cap"
    assert any("Path cap reached" in line for line in lines)
    assert len(_anchor_lines(lines)) == 1, "the created registration crosses one boundary"


@pytest.mark.asyncio
async def test_without_a_booted_session_the_operator_surface_refuses_loudly() -> None:
    """No session ⇒ a named refusal, never a silent drop."""
    session = session_for_test()
    await session.run()
    session.registration_context = _context(None)

    with pytest.raises(RuntimeError, match="no live crawl session"):
        await session.enqueue_path([("0x" + "11" * 20, 1, None)])
    with pytest.raises(RuntimeError, match="no live crawl session"):
        await session.trigger_discovery(bound=1)
