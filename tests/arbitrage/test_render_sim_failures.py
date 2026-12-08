"""Tests for the ``[sim-fail]`` per-candidate simulator-failure renderer.

The ``[sim]`` summary line collapses every failed candidate into a
``name=count`` breakdown. ``_render_sim_failures`` augments that aggregate
with a per-candidate ``[sim-fail]`` line, joining the Rust core's per-path
record (``path_id`` + ``bucket`` + the failing call index + the raw revert
bytes) to the path's hop token summary so the operator can identify WHICH
path reverted against WHICH pools.

The renderer reads the batch render view's two failure attributes
(``failures: list[dict]`` and ``path_infos: dict[int, dict]``), so these build
the real :class:`MergedOutcome` — no double, no PyO3 round-trip. ``path_infos``
values are plain dicts (``{path_type, hops: [hop_dict, …]}``), not the retired
``*HopInfo`` dataclasses.
"""

from __future__ import annotations

from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest

from degenbot.diagnostics import FailureAction, failure_action
from degenbot.exceptions.base import DegenbotValueError
from degenbot.logging import logger as bot_logger
from degenbot.runner import _render
from degenbot.runner._render import (
    MergedOutcome,
    _render_sim_failures,
    format_failure_breakdown,
    hop_fields,
)
from tests.helpers import verdict_probe as probe
from tests.helpers.sim_records import failure_record, reverting_frame

# ── Fixtures ─────────────────────────────────────────────────────────────


@pytest.fixture(autouse=True)
def _capture_renderer_logs(caplog: pytest.LogCaptureFixture) -> Iterator[None]:
    bot_logger.addHandler(caplog.handler)
    try:
        yield
    finally:
        bot_logger.removeHandler(caplog.handler)


#: One failure in the bucket the ignore-set tests name.
_EMPTY_FAILURE: dict[str, Any] = {
    "candidate": {"path_id": 1, "deployment_id": 1},
    "bucket": "empty",
    "fail_index": 3,
    "revert_data": "0x",
}

WETH = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
USDC = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"


def _hops() -> list[dict[str, Any]]:
    """A 2-hop WETH→USDC→WETH path for the hop-token-summary check.

    Plain dicts (the ``outcome.path_infos`` render shape) — the
    retired ``V2HopInfo`` dataclass is gone. The renderer reads ``family``
    + ``token0/1_address`` / ``zfo`` off the dict directly.
    """
    return [
        {
            "family": "v2",
            "pool_address": "0x" + "b1" * 20,
            "token0_address": WETH,
            "token1_address": USDC,
            "fee": 30,
            "zfo": True,
        },
        {
            "family": "v2",
            "pool_address": "0x" + "b2" * 20,
            "token0_address": USDC,
            "token1_address": WETH,
            "fee": 30,
            "zfo": False,
        },
    ]


def _outcome(failures: list[dict[str, Any]]) -> MergedOutcome:
    """A batch render view carrying only the renderer-read failure attrs."""
    path_info = {"path_type": "V2-V2", "hops": _hops()}
    return MergedOutcome(
        gas_profitable=[],
        gas_unprofitable=[],
        exception_count=0,
        fail_count=len(failures),
        candidate_count=len(failures),
        suppressed_count=0,
        fail_buckets={},
        failures=failures,
        path_infos={1: path_info, 2: path_info},
    )


def _render(
    outcome: MergedOutcome,
    *,
    armed: bool = False,
    ignore: str = "",
    action: FailureAction | None = None,
) -> None:
    """Render one failure batch with the tripwire values threaded explicitly.

    The renderer takes the resolved trap values as parameters, so a test arms
    or disarms by passing them rather than by poking the process verdict, and
    hands the resolved ``sim_failure`` bucket action down the same way.
    """
    _render_sim_failures(
        outcome,
        current_block=100,
        sim_exit_on_fail=armed,
        exit_ignore_buckets=ignore,
        sim_failure_action=action,
    )


# ── Tests ─────────────────────────────────────────────────────────────────


def test_no_failures_emits_nothing(caplog: pytest.LogCaptureFixture) -> None:
    with caplog.at_level("INFO", logger="degenbot"):
        _render(_outcome([]))
    assert not any("[sim-fail]" in r.message for r in caplog.records)


def test_each_failure_emits_one_line_with_attribution(caplog: pytest.LogCaptureFixture) -> None:
    failures = [
        {
            "candidate": {"path_id": 1, "deployment_id": 1},
            "bucket": "Panic(0x11)",
            "fail_index": 3,
            "revert_data": "0x4e487b71" + "0" * 56 + "11",
        },
        {
            "candidate": {"path_id": 2, "deployment_id": 1},
            "bucket": "CurrencyNotSettled",
            "fail_index": None,
            "revert_data": "0x5212cba1",
        },
    ]
    with caplog.at_level("INFO", logger="degenbot"):
        _render(_outcome(failures))

    lines = [r.message for r in caplog.records if r.message.startswith("[sim-fail]")]
    assert len(lines) == 2
    assert "path=1" in lines[0]
    assert "type=V2-V2" in lines[0]
    assert "bucket=Panic(0x11)" in lines[0]
    assert "fail_idx=3" in lines[0]
    assert "revert=0x4e487b71" in lines[0]
    assert "hops=" in lines[0]
    # Non-revert bucket has fail_idx=None + a short revert selector.
    assert "path=2" in lines[1]
    assert "bucket=CurrencyNotSettled" in lines[1]
    assert "fail_idx=None" in lines[1]
    assert "revert=0x5212cba1" in lines[1]


def test_missing_path_info_falls_back_gracefully(caplog: pytest.LogCaptureFixture) -> None:
    # path_id 99 isn't in path_infos → renderer must not crash, emits "(path_info missing)".
    failures = [
        {
            "candidate": {"path_id": 777, "deployment_id": 1},
            "bucket": "rpc-failed",
            "fail_index": None,
            "revert_data": "0x",
        }
    ]
    with caplog.at_level("INFO", logger="degenbot"):
        _render(_outcome(failures))
    lines = [r.message for r in caplog.records if r.message.startswith("[sim-fail]")]
    assert len(lines) == 1
    assert "path=777" in lines[0]
    assert "type=?" in lines[0]
    assert "bucket=rpc-failed" in lines[0]
    assert "fail_idx=None" in lines[0]
    assert "revert=0x" in lines[0]
    assert "hops=(path_info missing)" in lines[0]


def test_overflow_emits_summary_trailing_line(caplog: pytest.LogCaptureFixture) -> None:
    # 30 failures over the cap (25) → 25 lines + 1 "… (+5 more)" trailing line.
    failures = [
        {
            "candidate": {"path_id": i, "deployment_id": 1},
            "bucket": "no-profit",
            "fail_index": None,
            "revert_data": "0x",
        }
        for i in range(30)
    ]
    with caplog.at_level("INFO", logger="degenbot"):
        _render(_outcome(failures))
    lines = [r.message for r in caplog.records if r.message.startswith("[sim-fail]")]
    detail_lines = [m for m in lines if "path=" in m]
    summary_lines = [m for m in lines if "(+5 more)" in m]
    assert len(detail_lines) == 25
    assert len(summary_lines) == 1
    assert "(+5 more)" in summary_lines[0]


def test_reverting_frame_surfaces_deep_attribution(caplog: pytest.LogCaptureFixture) -> None:
    # The inspector-captured reverting frame: the CONTRACT
    # that reverted (not the top-level bubble), its call depth, selector, + the
    # classify_revert label. Plus the swaps captured before the revert. The
    # record is the FACTORY's full shape, so the frame carries all eight keys
    # (including the outcome half) and the capture is the recorded swap row.
    failures = [
        failure_record(
            candidate={"path_id": 1, "deployment_id": 1},
            reverting_frame=reverting_frame(),
        )
    ]
    with caplog.at_level("INFO", logger="degenbot"):
        _render(_outcome(failures))
    lines = [r.message for r in caplog.records if r.message.startswith("[sim-fail]")]
    assert len(lines) == 1
    line = lines[0]
    # The deep attribution surfaces — NOT the top-level ``fail_idx=`` bubble.
    assert "revert@depth=2" in line
    assert "target=0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" in line
    assert "sel=0xdeadbeef" in line
    assert "label=unknown:0xcafebabe" in line
    assert "swaps_before=1" in line
    assert "revert=0xcafebabe" in line
    assert "bucket=unknown:0xcafebabe" in line
    assert "hops=" in line
    # The top-level bubble fallback must NOT appear when reverting_frame is set.
    assert "fail_idx=" not in line


# ── The [sim-trace] frame shape (CallFrame.outcome is non-optional) ──────

#: One frame as the Rust failure record builds it — the eight keys the
#: ``reverting_frame`` dict carries (``pool_id`` is ``None`` here: the reverting
#: frame is the executor, not a pool). ``CallFrame.outcome`` is a plain
#: ``FrameOutcome``, so the outcome always arrives as ``outcome_kind`` + ``gas_used``
#: and there is no null arm for the reader to tolerate.
_REVERTING_FRAME: dict[str, Any] = reverting_frame()

#: The compact per-frame trace the Rust no-profit renderer emits (ONE string per
#: closed frame, each naming its outcome).
_CALL_TRACE: list[str] = [
    f"d1:{'0x' + 'ab' * 20}:0xab5898e8:ok=g21000",
    f"d2:{'0x' + 'cd' * 20}:0xdeadbeef:revert=g5000",
]


def test_the_sim_trace_frame_shape_renders_an_always_present_outcome(
    caplog: pytest.LogCaptureFixture,
) -> None:
    """The ``[sim-trace]`` reader tolerates ``CallFrame.outcome`` being non-optional.

    Every closed frame carries a concrete outcome, so the record's ``reverting_frame``
    dict answers ``outcome_kind`` + ``gas_used`` unconditionally and the compact
    ``call_trace`` carries one rendered line per frame with its outcome in it. The
    reader renders the frame dict onto the ``[sim-fail]`` line and the frame list onto
    ``[sim-trace]`` verbatim — no arm of either reads an optional outcome.
    """
    failures = [
        failure_record(
            candidate={"path_id": 1, "deployment_id": 1},
            fail_index=0,
            reverting_frame=dict(_REVERTING_FRAME),
            call_trace=list(_CALL_TRACE),
        )
    ]
    with caplog.at_level("DEBUG", logger="degenbot"):
        _render(_outcome(failures))

    fail_line = next(r.message for r in caplog.records if r.message.startswith("[sim-fail]"))
    assert "kind=revert" in fail_line
    assert "gas=21000" in fail_line

    trace_line = next(r.message for r in caplog.records if r.message.startswith("[sim-trace]"))
    frames = trace_line.split("frames=", 1)[1].split(";")
    assert len(frames) == len(_CALL_TRACE)
    assert all("=g" in frame for frame in frames), "every frame names its outcome and gas"


# ── format_failure_breakdown ─────────────────────────────────────────────


def test_format_breakdown_sorts_by_count_desc_then_name() -> None:
    """Breakdown lists the most common root cause first for at-a-glance reading."""
    buckets = {
        "CurrencyNotSettled": 9,
        "no-profit": 5,
        "ERC20: transfer amount exceeds balance": 2,
        "rpc-failed": 9,  # tie with CurrencyNotSettled → name breaks tie
    }
    breakdown = format_failure_breakdown(buckets)
    # Ties (9==9) broken by name → "CurrencyNotSettled" before "rpc-failed".
    # Remaining entries ordered by count desc → no-profit(5) before ERC20…(2).
    assert breakdown == (
        "CurrencyNotSettled=9 rpc-failed=9 no-profit=5 ERC20: transfer amount exceeds balance=2"
    )


def test_format_breakdown_empty() -> None:
    """An empty tally yields the empty string (caller skips the suffix)."""
    result = format_failure_breakdown({})
    assert isinstance(result, str)
    assert len(result) == 0


# ── hop_fields: the ONE family-string → PoolKind read ────────────────────


def test_unknown_hop_family_raises_in_strict_mode() -> None:
    """A family string outside the PoolKind taxonomy raises in strict mode (the
    [profit] render path) — an unknown render-seam family is loud, never
    silently branched. Lenient mode (``default=``) keeps the fixture-dump
    semantics and is exercised by every tripwire test above.
    """
    with pytest.raises(ValueError, match="Unsupported hop family: 'V5'"):
        hop_fields({"family": "V5"})


# ── failure_action: the real Rust matrix → FailureAction members ─────────


@pytest.mark.parametrize(
    ("kind", "reason", "expected"),
    [
        ("verify_mismatch", None, FailureAction.QUARANTINE),
        ("sim_failure", None, FailureAction.EVENT),
        ("sim_failure", "revert_pool_state", FailureAction.EVENT),
        ("sim_failure", "pre_encode", FailureAction.QUARANTINE),
        ("sim_failure", "revert_economics", FailureAction.OBSERVE),
        ("sim_failure", "rpc", FailureAction.EVENT),
        ("submit_failure", None, FailureAction.EVENT),
        ("monitor_failure", None, FailureAction.EVENT),
        ("ws_completeness", None, FailureAction.EXIT),
        ("drain_stall", None, FailureAction.EXIT),
        ("drain_dead", None, FailureAction.EXIT),
        ("late_log", None, FailureAction.EVENT),
        ("brand_new_bucket", None, FailureAction.EVENT),  # the evolution floor
    ],
)
def test_failure_action_maps_the_rust_matrix(
    kind: str, reason: str | None, expected: FailureAction
) -> None:
    """The Rust ``failure_policy`` matrix is the single source of truth; the
    wrapper returns its spellings as FailureAction MEMBERS (this consults the
    real PyO3 pyfunction — no stub, no process-global override installed)."""
    assert failure_action(kind, reason) is expected


def test_failure_action_wire_drift_raises(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A wire string outside the FailureAction vocabulary is Rust/Python
    matrix drift — loud. Stubbed at the ``_diagnostics.failure_action`` FFI
    boundary (the module attribute; the wrapper exposes no injectable seam)."""
    import degenbot.diagnostics as diag

    monkeypatch.setattr(
        diag._diagnostics,
        "failure_action",
        lambda kind, reason=None: "obliterate",
    )
    with pytest.raises(DegenbotValueError, match="Unrecognized failure action 'obliterate'"):
        failure_action("sim_failure", None)


# ── The fixture dump renders the record's REAL figures ──────────────────


def _fixture_lines(caplog: pytest.LogCaptureFixture) -> list[str]:
    """The ``[sim-fixture]`` lines a trap-armed render emitted."""
    return [r.message for r in caplog.records if r.message.startswith("[sim-fixture]")]


def test_the_fixture_dump_prints_the_solver_amounts_in_hex(
    caplog: pytest.LogCaptureFixture,
) -> None:
    """A no-profit dump is EVIDENCE: the request's input, the solver's expected
    per-hop outputs and the captured swap count all render on the header line —
    as ``0x``-hex, the engine's own spelling, not decimal ints.

    The trap exists to capture a fixture; a dump whose amounts render as ``0``
    and ``[]`` (the pre-threading shape) is an artifact.
    """
    failures = [
        {
            "candidate": {"path_id": 1, "deployment_id": 1},
            "bucket": "no-profit",
            "fail_index": None,
            "revert_data": "0x",
            "optimal_input": 1_000,
            "hop_outputs": [1_100, 1_000],
            "captured_swaps": [
                {
                    "family": "v2",
                    "emitter": "0x" + "bb" * 20,
                    "amount0": -1_000,
                    "amount1": 990,
                    "sqrt_price_x96": 0,
                    "liquidity": 0,
                    "tick": 0,
                }
            ],
        }
    ]
    with pytest.raises(SystemExit), caplog.at_level("ERROR", logger="degenbot"):
        _render(_outcome(failures), armed=True, action=FailureAction.EXIT)

    line = next(m for m in _fixture_lines(caplog) if "path=1 " in m)
    assert "optimal_input=0x3e8" in line
    assert "hop_outputs=[0x44c, 0x3e8]" in line
    assert "swaps=1" in line
    assert "bucket=no-profit" in line
    # The expected amounts render hex on the hop header too.
    assert any("hop_outputs=[0x44c, 0x3e8]" in m for m in _fixture_lines(caplog))


def test_the_fixture_dump_shows_an_empty_swap_set_as_the_no_op_shape(
    caplog: pytest.LogCaptureFixture,
) -> None:
    """The emptiness discriminator is on the line: the engine NAMES the shape
    (``execute-no-op``) and the renderer shows ``swaps=0``, so "execute() did
    nothing" is never inferred from an empty list on a record that also claims
    an economic no-profit.
    """
    failures = [
        {
            "candidate": {"path_id": 1, "deployment_id": 1},
            "bucket": "execute-no-op",
            "fail_index": None,
            "revert_data": "0x",
            "optimal_input": 1_000,
            "hop_outputs": [1_000],
            "captured_swaps": [],
        }
    ]
    with pytest.raises(SystemExit), caplog.at_level("ERROR", logger="degenbot"):
        _render(_outcome(failures), armed=True, action=FailureAction.EXIT)

    line = next(m for m in _fixture_lines(caplog) if "path=1 " in m)
    assert "bucket=execute-no-op" in line
    assert "swaps=0" in line
    assert not any("captured[" in m for m in _fixture_lines(caplog))


def test_a_record_without_solver_figures_renders_unset_not_zero(
    caplog: pytest.LogCaptureFixture,
) -> None:
    """A record that carries no solver figure renders ``unset`` — a missing
    value must not masquerade as a measured ``0x0``.

    The record's shape is whole (the serializer sets every key), so the absent
    figures arrive as ``None``. The empty swap set beside them is the other
    half of the rule: an explicit ``[]`` IS a measurement and renders ``0``.
    """
    failures = [
        failure_record(
            candidate={"path_id": 1, "deployment_id": 1},
            bucket="rpc-failed",
            fail_index=None,
            revert_data="0x",
            optimal_input=None,
            hop_outputs=None,
            captured_swaps=[],
        )
    ]
    with pytest.raises(SystemExit), caplog.at_level("ERROR", logger="degenbot"):
        _render(_outcome(failures), armed=True, action=FailureAction.EXIT)

    line = next(m for m in _fixture_lines(caplog) if "path=1 " in m)
    assert "optimal_input=unset" in line
    assert "hop_outputs=unset" in line
    assert "swaps=0" in line, "an explicit empty capture is a MEASURED zero"


def test_a_partial_record_renders_its_absent_capture_as_unset(
    caplog: pytest.LogCaptureFixture,
) -> None:
    """The readers never fabricate a figure for a key the record does not carry.

    The serializer sets every key, so a record WITHOUT ``captured_swaps`` /
    ``call_trace`` / ``reverted_swaps`` is a PARTIAL one. The renderers state
    the absence (``swaps=unset``, ``frames=unset``, ``n=unset``) instead of
    reporting a measured ``0`` — the header line's ``swaps=0`` for a missing
    capture was the fabrication this pins.
    """
    partial = {
        "candidate": {"path_id": 1, "deployment_id": 1},
        "bucket": "rpc-failed",
        "fail_index": None,
        "revert_data": "0x",
    }
    with pytest.raises(SystemExit), caplog.at_level("DEBUG", logger="degenbot"):
        _render(_outcome([partial]), armed=True, action=FailureAction.EXIT)

    line = next(m for m in _fixture_lines(caplog) if "path=1 " in m)
    assert "swaps=unset" in line
    assert "revert=0x…" in line
    rendered = [r.message for r in caplog.records]
    assert "[sim-trace] path=1 frames=unset" in rendered
    assert "[sim-revswaps] path=1 n=unset" in rendered
    assert not any("[sim-logfull]" in m for m in rendered), (
        "an absent hook count renders no log-full line (its presence gate)"
    )


def test_the_capture_diagnostics_distinguish_empty_from_absent(
    caplog: pytest.LogCaptureFixture,
) -> None:
    """An explicit empty capture renders ``0``; an absent one renders ``unset``.

    Both halves over one pair of records, so a renderer that collapsed them (the
    ``or []`` that reported ``0`` frames for a capture never asked) fails here
    whichever way it collapses.
    """
    measured = failure_record(
        candidate={"path_id": 1, "deployment_id": 1},
        call_trace=[],
        reverted_swaps=[],
        log_hook_firings=0,
    )
    absent = failure_record(
        candidate={"path_id": 2, "deployment_id": 1},
        call_trace=None,
        reverted_swaps=None,
        log_hook_firings=None,
    )
    with caplog.at_level("DEBUG", logger="degenbot"):
        _render(_outcome([measured, absent]))

    rendered = [r.message for r in caplog.records]
    assert "[sim-trace] path=1 frames=0" in rendered
    assert "[sim-revswaps] path=1 n=0" in rendered
    assert any(
        m.startswith("[sim-logfull] path=1 log_full=0 captured=1 reverted=0") for m in rendered
    ), "a stated hook count of 0 renders the log-full line"
    assert "[sim-trace] path=2 frames=unset" in rendered
    assert "[sim-revswaps] path=2 n=unset" in rendered
    assert not any(m.startswith("[sim-logfull] path=2") for m in rendered)


# ── Tripwire bucket-fatal semantics (fail hard + loud, no default mask) ──


def test_sim_failures_continue_by_default(caplog: pytest.LogCaptureFixture) -> None:
    """ADR-040: the default ``sim_failure`` bucket action is ``event`` - the
    renderer logs the keyed loud event and the bot KEEPS RUNNING. The
    Fail-fast-by-default is retired; exit is now an explicit
    per-bucket operator override (``[failure_policy]`` in config.toml), not an
    implicit default.
    """
    failures = [
        {
            "candidate": {"path_id": 1, "deployment_id": 1},
            "bucket": "empty",
            "fail_index": 3,
            "revert_data": "0x",
        }
    ]
    with caplog.at_level("INFO", logger="degenbot"):
        _render(_outcome(failures), armed=True)
    # No exit: the trap logs the loud continuing event instead.
    traps = [r.message for r in caplog.records if "[sim-trap]" in r.message]
    assert any("continuing" in m for m in traps), "default must continue, not exit"
    assert any("[sim-fail]" in r.message for r in caplog.records)


def test_ignoring_a_bucket_opts_the_trap_out(caplog: pytest.LogCaptureFixture) -> None:
    """Narrowing an armed trap is an EXPLICIT operator opt-in, not a default.
    The ignore set is the declared ``simulation.exit_ignore_buckets`` key, so
    the trap stays armed and the named bucket stops counting. There is no
    implicit mask: an armed process with no list still traps. The EXIT action
    is injected as the resolved bucket action — reaching the policy (the trap
    did not short-circuit) would SystemExit and fail the test.
    """
    armed, ignore = _arm_from(
        {"DEGENBOT_SIM_EXIT_ON_FAIL": "1", "DEGENBOT_SIM_EXIT_IGNORE_BUCKETS": "empty"},
        operator_file=None,
    )
    with caplog.at_level("INFO", logger="degenbot"):
        _render(_outcome([_EMPTY_FAILURE]), armed=armed, ignore=ignore, action=FailureAction.EXIT)
    assert armed is True
    # The ignored bucket short-circuits the trap: reaching here without a
    # SystemExit is the assertion, and the failure line still rendered.
    assert any("[sim-fail]" in r.message for r in caplog.records)


def test_the_operator_file_can_ignore_a_bucket_too(tmp_path: Path) -> None:
    """The file layer narrows the trap, which only the environment could."""
    body = "sim_exit_on_fail = true\nexit_ignore_buckets = 'empty'\n"
    with probe.operator_file(f"[simulation]\n{body}") as written:
        armed, ignore = _arm_from(operator_file=written)
    _render(_outcome([_EMPTY_FAILURE]), armed=armed, ignore=ignore, action=FailureAction.EXIT)
    assert armed is True
    assert ignore == "empty"


def test_operator_exit_override_still_traps(
    caplog: pytest.LogCaptureFixture,
) -> None:
    """The exit path survives ADR-040: when the operator's per-bucket policy
    says ``exit`` for ``sim_failure`` (a ``[failure_policy]`` override), the
    trap fires (``SystemExit(3)``) after the fixture dump. This test injects
    the resolved EXIT action - the real resolution is boot-validated
    Rust-side; here we deterministically test the EXIT WIRING without mutating
    process-global Rust state.
    """
    failures = [
        {
            "candidate": {"path_id": 1, "deployment_id": 1},
            "bucket": "Error(string)",
            "fail_index": 3,
            "revert_data": "0x08c379a0",
        }
    ]
    with pytest.raises(SystemExit) as ei, caplog.at_level("INFO", logger="degenbot"):
        _render(_outcome(failures), armed=True, action=FailureAction.EXIT)
    assert ei.value.code == 3
    assert any("[sim-trap]" in r.message for r in caplog.records)


# ── Which layer decides the armed state ──────────────────────────────────


def _arm_from(
    env: dict[str, str] | None = None,
    *,
    operator_file: Path | None = None,
) -> tuple[bool, str]:
    """The trap's armed state and ignore set for a hypothetical cascade.

    The renderer takes both as values its caller resolved, so a test resolves
    them through ``resolve_hypothetical`` and hands them in: the declared
    ``simulation.*`` keys decide, with no fresh interpreter involved.
    """
    values = probe.hypothetical_values(env, operator_file=operator_file)
    return (
        bool(values.simulation.sim_exit_on_fail),
        str(values.simulation.exit_ignore_buckets),
    )


def test_a_bare_invocation_leaves_the_tripwire_disarmed(tmp_path: Path) -> None:
    """THE POSTURE, named: nothing arms the tripwire, so it does not fire.

    ``simulation.sim_exit_on_fail`` declares ``false``, and the trap reads that
    declared value, where it used to default to armed inside Python. So an
    invocation that names no layer at all is DISARMED. The shipped run is
    unaffected: ``run_bot.sh`` already exports
    ``DEGENBOT_SIM_EXIT_ON_FAIL=0``, so the deployment posture is the one the
    schema already declared. What this pins is that a process which
    configures nothing no longer inherits a tripwire from Python.
    """
    with probe.operator_file("[simulation]\n") as written:
        armed, ignore = _arm_from(operator_file=written)
    assert armed is False, "an invocation that names no layer is disarmed"
    _render(_outcome([_EMPTY_FAILURE]), armed=armed, ignore=ignore)


def test_the_operator_file_can_arm_the_tripwire(tmp_path: Path) -> None:
    """The file layer reaches the trap in the arming direction too.

    The pair of file-layer tests is the point: a change that left the trap
    permanently off would pass the disarming test alone.
    """
    with probe.operator_file("[simulation]\nsim_exit_on_fail = true\n") as written:
        armed, ignore = _arm_from(operator_file=written)
    assert armed is True, "the file layer must be able to arm the trap"
    with pytest.raises(SystemExit) as ei:
        _render(_outcome([_EMPTY_FAILURE]), armed=armed, ignore=ignore, action=FailureAction.EXIT)
    assert ei.value.code == 3


def test_the_operator_file_can_disarm_the_tripwire(tmp_path: Path) -> None:
    """The file layer is honoured in the disarming direction too.

    An operator who wrote ``sim_exit_on_fail = false`` into the operator file
    -- the primary layer -- had it ignored, because the trap read only the
    process environment and armed itself otherwise.
    """
    with probe.operator_file("[simulation]\nsim_exit_on_fail = false\n") as written:
        armed, ignore = _arm_from(operator_file=written)
    assert armed is False, "the operator file must be able to disarm"
    _render(_outcome([_EMPTY_FAILURE]), armed=armed, ignore=ignore)
