"""Log-level contract for the submit-leaf record renderer + the smoke FSM.

A default-INFO live run must surface WHY a submission did not happen. The
BROADCAST_FAILED skip reason was historically logged at DEBUG, so a relay
outage or an underpriced replacement could silence a live bot for hours.

The silent-veto smoke FSM's input is the resolved display policy
(``DisplayPolicy.vetoed``), so the veto predicate and the throttle live on
typed values rather than on a session the renderer would have to reach into.
"""

from __future__ import annotations

import dataclasses

from degenbot.runner import _dispatch as dispatch_module
from degenbot.runner import _render
from degenbot.runner._render import DisplayPolicy, MergedOutcome
from tests.helpers.seam import CandidateId

#: A drained batch that carried nothing at all (the falsy render view).
_EMPTY_BATCH = MergedOutcome(
    gas_profitable=[],
    gas_unprofitable=[],
    exception_count=0,
    fail_count=0,
    candidate_count=0,
    suppressed_count=0,
    fail_buckets={},
    failures=[],
    path_infos={},
)


class _CapturingLogger:
    """A recording logger double rendering the standard lazy ``%`` args."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, str]] = []

    def _cap(self, level: str, msg: str, *args: object) -> None:
        if args:
            msg = msg % args
        self.calls.append((level, msg))

    def info(self, msg: str, *args: object) -> None:
        self._cap("info", msg, *args)

    def warning(self, msg: str, *args: object) -> None:
        self._cap("warning", msg, *args)

    def debug(self, msg: str, *args: object) -> None:
        self._cap("debug", msg, *args)

    def error(self, msg: str, *args: object) -> None:
        self._cap("error", msg, *args)


def test_broadcast_failure_renders_at_warning() -> None:
    rec = dispatch_module.SkippedRecord(
        candidate=CandidateId(path_id=7, deployment_id=1),
        reason=dispatch_module.SubmitSkipReason.BROADCAST_FAILED,
        detail="relay unreachable",
    )

    captured = _CapturingLogger()

    # The drain's submit-record render (the executor publishes the raw lane
    # records; `render_submit_records` is its display leaf).
    dispatch_module.render_submit_records([rec], logger=captured)

    assert any(
        level == "warning" and "relay unreachable" in msg for level, msg in captured.calls
    ), f"expected a warning naming the failure detail, got {captured.calls}"


def test_every_submit_skip_reason_has_a_render_path() -> None:
    """Every SubmitSkipReason member either renders a line or is the documented
    silent DRY_RUN; a future member without an arm trips the explicit fallback."""
    saw_line_for: set[dispatch_module.SubmitSkipReason] = set()
    for reason in dispatch_module.SubmitSkipReason:
        rec = dispatch_module.SkippedRecord(
            candidate=CandidateId(path_id=7, deployment_id=1),
            reason=reason,
        )
        captured = _CapturingLogger()
        histogram = dispatch_module.render_submit_records([rec], logger=captured)
        assert histogram == {reason.name: 1}
        if reason is dispatch_module.SubmitSkipReason.DRY_RUN:
            assert captured.calls == [], "dry_run is already logged above"
        else:
            assert captured.calls, f"{reason} rendered no [dispatch] line"
            saw_line_for.add(reason)

    assert dispatch_module.SubmitSkipReason.NONCE_CONTENDED in saw_line_for
    captured = _CapturingLogger()
    dispatch_module.render_submit_records(
        [
            dispatch_module.SkippedRecord(
                candidate=CandidateId(path_id=8, deployment_id=1),
                reason=dispatch_module.SubmitSkipReason.NONCE_CONTENDED,
            )
        ],
        logger=captured,
    )
    assert any("nonce contended" in msg for _level, msg in captured.calls)


def _live_policy() -> DisplayPolicy:
    return DisplayPolicy(live=True, sim_exit_on_fail=False, exit_ignore_buckets="")


def _outcome_with_candidate() -> MergedOutcome:
    return dataclasses.replace(_EMPTY_BATCH, gas_profitable=[object()], candidate_count=1)


def test_silent_veto_streak_warns_once() -> None:
    """Live-armed + gate-clearing candidates + zero submissions, repeatedly,
    must produce exactly one throttled WARN naming the skip reasons."""
    captured = _CapturingLogger()

    skip = dispatch_module.SkippedRecord(
        candidate=CandidateId(path_id=7, deployment_id=1),
        reason=dispatch_module.SubmitSkipReason.POOLS_CLAIMED,
    )
    smoke = dispatch_module.SubmissionSmoke()
    outcome = _outcome_with_candidate()
    policy = _live_policy()

    for _ in range(4):
        dispatch_module.track_submission_smoke(
            smoke, outcome, [skip], policy=policy, logger=captured
        )

    stall_warnings = [m for lvl, m in captured.calls if lvl == "warning" and "no submissions" in m]
    assert len(stall_warnings) == 1, f"expected one throttled stall warn, got {captured.calls}"

    real_submitted = dispatch_module.SubmittedRecord(
        candidate=CandidateId(path_id=7, deployment_id=1),
        tx_hash="0xabc",
        nonce=3,
    )
    dispatch_module.track_submission_smoke(
        smoke, outcome, [real_submitted], policy=policy, logger=captured
    )
    assert smoke.streak == 0


class TestDisplayPolicyVeto:
    """The veto predicate: the live-armed disposition gate on the FSM input."""

    def test_a_live_batch_with_candidates_and_no_submission_is_vetoed(self) -> None:
        assert _live_policy().vetoed(_outcome_with_candidate(), 0) is True

    def test_a_submission_clears_the_veto(self) -> None:
        assert _live_policy().vetoed(_outcome_with_candidate(), 1) is False

    def test_a_candidate_free_batch_is_not_a_veto(self) -> None:
        assert _live_policy().vetoed(_EMPTY_BATCH, 0) is False

    def test_a_dry_run_batch_is_not_a_veto(self) -> None:
        dry_run = DisplayPolicy(live=False, sim_exit_on_fail=False, exit_ignore_buckets="")
        assert dry_run.vetoed(_outcome_with_candidate(), 0) is False


class TestSubmissionSmokeFsm:
    """The per-session smoke FSM's `Quiet | Streak | Warn` transitions."""

    def test_first_warn_fires_on_any_monotonic_clock_origin(self) -> None:
        """A fresh boot's monotonic clock starts near zero, so `now` can sit
        INSIDE the 300s throttle window; the never-warned state must not be
        conflated with `last_warn=0.0` - the first full-veto streak WARNs on
        the third veto no matter what the clock reads."""
        smoke = dispatch_module.SubmissionSmoke()
        verdict = dispatch_module.SubmissionSmokeVerdict

        assert smoke.observe(vetoed=False, now=10.0) is verdict.QUIET
        assert smoke.observe(vetoed=True, now=110.0) is verdict.STREAK
        assert smoke.observe(vetoed=True, now=210.0) is verdict.STREAK
        assert smoke.observe(vetoed=True, now=260.0) is verdict.WARN

        # Once warned, the 300s throttle anchors at that warning.
        assert smoke.observe(vetoed=True, now=261.0) is verdict.STREAK
        assert smoke.observe(vetoed=True, now=561.0) is verdict.WARN

    def test_quiet_streak_warn_and_throttle(self) -> None:
        smoke = dispatch_module.SubmissionSmoke()
        verdict = dispatch_module.SubmissionSmokeVerdict

        # A mature monotonic clock (host up for hours): the first WARN fires
        # on the third consecutive veto; `last_warn=0.0` is out of the
        # window because the clock is already past the interval.
        assert smoke.observe(vetoed=False, now=10_000.0) is verdict.QUIET
        assert smoke.streak == 0
        assert smoke.observe(vetoed=True, now=10_000.0) is verdict.STREAK
        assert smoke.observe(vetoed=True, now=10_000.0) is verdict.STREAK
        assert smoke.observe(vetoed=True, now=10_000.0) is verdict.WARN
        assert smoke.streak == 3
        # A second veto inside the throttle window stays STREAK.
        assert smoke.observe(vetoed=True, now=10_001.0) is verdict.STREAK
        # Re-arms once the window elapses.
        assert smoke.observe(vetoed=True, now=10_301.0) is verdict.WARN
        # A batch that submits (not vetoed) resets the FSM to Quiet.
        assert smoke.observe(vetoed=False, now=10_302.0) is verdict.QUIET
        assert smoke.streak == 0


def test_cap_and_stale_skips_emit_a_named_sim_none_line(monkeypatch) -> None:
    """The assembly's cap and pre-selection staleness drops are typed records;
    the render fold names each so an operator can distinguish an empty solve
    from rows the cap ate or every row being stale."""
    from degenbot.dispatch import AssemblyVerdict

    class _SkipRecord:
        def __init__(self, assembly, assembly_label: str, path_id: int) -> None:
            self.assembly = assembly
            self.candidate_id = CandidateId(path_id=path_id, deployment_id=1)
            self.assembly_label = assembly_label

    records = [
        _SkipRecord(AssemblyVerdict.SkipOverCap, "skip-over-cap", 7),
        _SkipRecord(AssemblyVerdict.SkipStale, "skip-stale", 8),
    ]
    captured = _CapturingLogger()
    monkeypatch.setattr(_render, "bot_logger", captured)

    outcome = MergedOutcome.from_records(records)

    assert not outcome, "skipped rows contribute nothing to the render counters"
    lines = [msg for level, msg in captured.calls if level == "debug"]
    assert any("path=7" in msg and "skip-over-cap" in msg for msg in lines), lines
    assert any("path=8" in msg and "stale" in msg for msg in lines), lines


def test_valid_below_threshold_receipt_names_its_path(monkeypatch) -> None:
    candidate = CandidateId(path_id=7, deployment_id=1)
    render_candidate = _render._RenderCandidate(
        candidate=candidate,
        gross_profit=12,
        net_profit=0,
        gas_used=123_456,
        priority_fee=0,
    )
    outcome = dataclasses.replace(
        _EMPTY_BATCH,
        gas_unprofitable=[render_candidate],
        candidate_count=1,
        path_infos={7: {"path_type": "V2-V3-V4", "hops": []}},
    )

    captured = _CapturingLogger()
    monkeypatch.setattr(_render, "bot_logger", captured)
    _render._render_profit_logs(outcome)

    messages = [message for level, message in captured.calls if level == "info"]
    assert any("[sim-ok] path=7 type=V2-V3-V4" in message for message in messages)
    assert any("net=0" in message for message in messages)
