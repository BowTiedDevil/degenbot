"""Tests for ``format_sim_diag_line``, the ``[sim-diag]`` line renderer.

The renderer's home is :mod:`degenbot.runner._render`: the line is a
**stays-Python** display concern (the amounts it reports are the Rust sim's own
captured swaps), so its regression coverage lives here.
"""

import json

from degenbot.dispatch import CandidateId
from degenbot.runner._render import SimDiagWindow, format_sim_diag_line
from tests.helpers.sim_records import failure_record


def test_format_sim_diag_line_emits_parseable_json_with_required_fields() -> None:
    """The [sim-diag] line is one JSON object parseable with json.loads.

    Carries the captured-swaps basis: candidate (path + deployment),
    path_type, solve_block, block, age, revert_info (the bucket), optimal_input,
    hop_outputs (expected), and captured_swaps (actual). The classifier
    compares hop_outputs[i] vs the i-th captured swap's output amount.
    """
    line = format_sim_diag_line(
        failure_record(),
        candidate=CandidateId(path_id=7, deployment_id=1),
        path_type="V2-V3-V4",
        window=SimDiagWindow(solve_block=100, block=103, age=3),
    )
    assert line.startswith("[sim-diag] "), "line is prefixed [sim-diag] "
    payload = json.loads(line[len("[sim-diag] ") :])
    assert payload["candidate"] == {"path_id": 7, "deployment_id": 1}
    assert payload["path_type"] == "V2-V3-V4"
    assert payload["solve_block"] == 100
    assert payload["block"] == 103
    assert payload["age"] == 3
    assert payload["revert_info"] == "unknown:0xcafebabe"
    assert payload["optimal_input"] == 1000
    assert payload["hop_outputs"] == [3000]
    swap = payload["captured_swaps"][0]
    assert swap["family"] == "v2"
    assert swap["amount0"] == -1000
    assert swap["amount1"] == 3000


def test_format_sim_diag_line_renders_an_absent_figure_as_unset() -> None:
    """An absent figure renders ``unset``, never a plausible zero or empty list.

    A taxonomy/emission path must never raise, so a partial record still emits a
    line — carrying ``unset`` for every figure it does not hold. The retired
    shape defaulted them (``optimal_input: null``, ``hop_outputs: []``), which
    spelled "the solver reported nothing" as "the solver reported zero".
    """
    absent = failure_record(optimal_input=None, hop_outputs=None, captured_swaps=None)
    # A record with no keys at all, and the whole SHAPE carrying explicit
    # Nones — ``dict.get`` cannot tell the two apart, and neither may the line.
    for record, revert_info in ((({}), "unset"), (absent, "unknown:0xcafebabe")):
        line = format_sim_diag_line(
            record,
            candidate=CandidateId(path_id=1, deployment_id=1),
            path_type="V2",
            window=SimDiagWindow(solve_block=1, block=1, age=0),
        )
        payload = json.loads(line[len("[sim-diag] ") :])
        assert payload["candidate"]["path_id"] == 1
        assert payload["revert_info"] == revert_info
        assert payload["optimal_input"] == "unset"
        assert payload["hop_outputs"] == "unset"
        assert payload["captured_swaps"] == "unset"


def test_format_sim_diag_line_renders_an_explicit_empty_as_measured() -> None:
    """An explicit empty list or zero IS a measurement and renders as itself.

    The other half of the rule: only a figure the record does not carry is
    ``unset``. A solver that reported ``0`` and an inspector that captured no
    swaps must keep that spelling, or absence and a measured nothing are one
    token.
    """
    line = format_sim_diag_line(
        failure_record(optimal_input=0, hop_outputs=[], captured_swaps=[]),
        candidate=CandidateId(path_id=2, deployment_id=1),
        path_type="V2",
        window=SimDiagWindow(solve_block=1, block=1, age=0),
    )
    payload = json.loads(line[len("[sim-diag] ") :])
    assert payload["optimal_input"] == 0
    assert payload["hop_outputs"] == []
    assert payload["captured_swaps"] == []
