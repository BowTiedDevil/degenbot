"""The valuation masked-default gate (scripts/hooks/valuation_masked_fallback_gate.py).

The gate is the enforcement for the masked-value defect on valuation paths: a
fallible read in a module that prices money must not fold its absence into a
default. These cases prove the detector and its population:

  * test_a_fallback_in_a_valuation_path_fails_the_gate drives each of the three
    forbidden combinators through the real gate and requires the finding to name
    the file and line.
  * test_saturating_without_a_reason_fails_the_gate and
    test_an_annotated_saturating_operation_passes pin the saturating-operation
    marker: an unannotated site fails, a reasoned one passes in both spellings.
  * test_a_marker_does_not_excuse_a_fallback pins that a saturating marker cannot
    excuse an unwrap_or site.
  * test_a_stale_marker_fails and test_a_reasonless_marker_fails pin the
    per-site annotation against a blanket waiver.
  * test_a_site_outside_the_paths_is_unrestricted and
    test_a_comment_or_string_naming_the_pattern_does_not_trip pin the scope: the
    path list is the boundary and the defect's own prose never trips the scan.
  * test_an_empty_path_list_fails_closed,
    test_a_path_row_without_a_justification_fails and
    test_a_path_entry_naming_an_absent_module_fails_closed pin the edges where
    the gate refuses rather than certifying.
  * test_the_paths_still_hold_every_defect_history_module is the anti-shrink
    ratchet, and test_the_gate_is_declared_in_the_registry pins the hook's
    registry entry and CI coverage.
  * test_the_committed_tree_is_clean runs the real gate over the real tree.
"""

from __future__ import annotations

import subprocess  # ruff: ignore[suspicious-subprocess-import]
import sys
import tomllib
from pathlib import Path

import pytest

from tests.repo_script import load_script

_REPO_ROOT = Path(__file__).resolve().parents[1]
_GATE = _REPO_ROOT / "scripts" / "hooks" / "valuation_masked_fallback_gate.py"
_PATHS = _REPO_ROOT / "scripts" / "hooks" / "valuation-paths.txt"
_REGISTRY = _REPO_ROOT / "scripts" / "gates.toml"
_GATE_ID = "valuation-masked-default"
_ENTRY = "scripts/hooks/valuation_masked_fallback_gate.py"

_VALUATION_MODULE = "rust/crates/fixture-crate/src/valuation.rs"
_OUTSIDE_MODULE = "rust/crates/fixture-crate/src/telemetry.rs"
_JUSTIFICATION = "the fixture module prices positions from provider reads"

_BARE_SITE = """pub fn price(read: Option<u64>) -> u64 {
    read.unwrap_or(0)
}
"""

_ELSE_SITE = """pub fn price(read: Option<u64>) -> u64 {
    read.unwrap_or_else(|| 0)
}
"""

_DEFAULT_SITE = """pub fn price(read: Option<u64>) -> u64 {
    read.unwrap_or_default()
}
"""

_CLEAN_SITE = """pub fn price(read: Option<u64>) -> Option<u64> {
    read
}
"""

_SATURATING_SITE = """pub fn fresh(updated: u64, timestamp: u64) -> bool {
    timestamp <= updated.saturating_add(600)
}
"""

_ANNOTATED = """pub fn fresh(updated: u64, timestamp: u64) -> bool {
    // valuation-saturating: a saturated expiry is beyond every u64 timestamp, so the cache is fresh
    timestamp <= updated.saturating_add(600)
}
"""

_TRAILING = """pub fn fresh(updated: u64, timestamp: u64) -> bool {
    timestamp <= updated.saturating_add(600) // valuation-saturating: saturation means never expired
}
"""

_MASKED_WITH_MARKER = """pub fn price(read: Option<u64>) -> u64 {
    // valuation-saturating: this reason belongs to a saturating operation that is not here
    read.unwrap_or(0)
}
"""

_STALE_MARKER = """pub fn value(read: u64) -> u64 {
    // valuation-saturating: this reason belongs to an operation deleted from the source
    read
}
"""

_REASONLESS_MARKER = """pub fn fresh(updated: u64, timestamp: u64) -> bool {
    // valuation-saturating:
    timestamp <= updated.saturating_add(600)
}
"""

_PROSE = """/// A note naming unwrap_or(0), unwrap_or_default(), and saturating_sub(1).
pub fn value(read: Option<u64>) -> Option<u64> {
    let _message = "unwrap_or(0) and saturating_add(1) are prose";
    read
}
"""

_DEFECT_HISTORY_PATHS = (
    "rust/crates/foundation/degenbot-pools/src/sim/curve_dy_io.rs",
    "rust/crates/integrations/degenbot-aave/src/analysis.rs",
    "rust/crates/engine/degenbot-bot/src/arb_engine/walk_telemetry.rs",
)


def _gate():
    return load_script("valuation_masked_fallback_gate", _GATE)


def _findings(source: str) -> list[tuple[str, int]]:
    gate = _gate()
    return [
        (violation.shape, violation.line) for violation in gate.scan_lines("planted.rs", source)
    ]


def _tree(tmp_path: Path, files: dict[str, str]) -> Path:
    tree = tmp_path / "tree"
    for relative, source in files.items():
        path = tree / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(source, encoding="utf-8")
    return tree


def _row(path: str, scope: str = "file", justification: str = _JUSTIFICATION) -> str:
    return f"{path}\t{scope}\t{justification}\n"


def _paths_file(tmp_path: Path, rows: str) -> Path:
    path = tmp_path / "valuation-paths.txt"
    path.write_text(rows, encoding="utf-8")
    return path


def _run(tree: Path | None, paths_file: Path | None) -> subprocess.CompletedProcess[str]:
    argv = [sys.executable, str(_GATE)]
    if tree is not None:
        argv += ["--root", str(tree)]
    if paths_file is not None:
        argv += ["--paths", str(paths_file)]
    return subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        argv, cwd=_REPO_ROOT, check=False, capture_output=True, text=True
    )


# --- the denied combinators --------------------------------------------------
@pytest.mark.parametrize("source", [_BARE_SITE, _ELSE_SITE, _DEFAULT_SITE])
def test_a_fallback_in_a_valuation_path_fails_the_gate(tmp_path, source):
    tree = _tree(tmp_path, {_VALUATION_MODULE: source})
    result = _run(tree, _paths_file(tmp_path, _row(_VALUATION_MODULE)))
    assert result.returncode == 1, result.stdout + result.stderr
    assert f"{_VALUATION_MODULE}:2: masked fallback" in result.stderr, result.stderr


def test_a_clean_valuation_path_passes(tmp_path):
    tree = _tree(tmp_path, {_VALUATION_MODULE: _CLEAN_SITE})
    result = _run(tree, _paths_file(tmp_path, _row(_VALUATION_MODULE)))
    assert result.returncode == 0, result.stdout + result.stderr
    assert "clean (1 file(s) in the valuation paths)" in result.stdout, result.stdout


def test_a_site_outside_the_paths_is_unrestricted(tmp_path):
    tree = _tree(
        tmp_path,
        {_VALUATION_MODULE: _CLEAN_SITE, _OUTSIDE_MODULE: _BARE_SITE},
    )
    result = _run(tree, _paths_file(tmp_path, _row(_VALUATION_MODULE)))
    assert result.returncode == 0, result.stdout + result.stderr


# --- the saturating-operation marker ----------------------------------------
def test_saturating_without_a_reason_fails_the_gate(tmp_path):
    tree = _tree(tmp_path, {_VALUATION_MODULE: _SATURATING_SITE})
    result = _run(tree, _paths_file(tmp_path, _row(_VALUATION_MODULE)))
    assert result.returncode == 1, result.stdout + result.stderr
    assert f"{_VALUATION_MODULE}:2: unannotated saturating operation" in result.stderr, (
        result.stderr
    )


def test_an_annotated_saturating_operation_passes(tmp_path):
    for source in (_ANNOTATED, _TRAILING):
        tree = _tree(tmp_path, {_VALUATION_MODULE: source})
        result = _run(tree, _paths_file(tmp_path, _row(_VALUATION_MODULE)))
        assert result.returncode == 0, result.stdout + result.stderr


def test_a_marker_does_not_excuse_a_fallback(tmp_path):
    tree = _tree(tmp_path, {_VALUATION_MODULE: _MASKED_WITH_MARKER})
    result = _run(tree, _paths_file(tmp_path, _row(_VALUATION_MODULE)))
    assert result.returncode == 1, result.stdout + result.stderr
    assert "masked fallback" in result.stderr, result.stderr
    assert "stale marker" in result.stderr, result.stderr


def test_a_stale_marker_fails(tmp_path):
    tree = _tree(tmp_path, {_VALUATION_MODULE: _STALE_MARKER})
    result = _run(tree, _paths_file(tmp_path, _row(_VALUATION_MODULE)))
    assert result.returncode == 1, result.stdout + result.stderr
    assert f"{_VALUATION_MODULE}:2: stale marker" in result.stderr, result.stderr


def test_a_reasonless_marker_fails(tmp_path):
    tree = _tree(tmp_path, {_VALUATION_MODULE: _REASONLESS_MARKER})
    result = _run(tree, _paths_file(tmp_path, _row(_VALUATION_MODULE)))
    assert result.returncode == 1, result.stdout + result.stderr
    assert "marker without a reason" in result.stderr, result.stderr


def test_a_comment_or_string_naming_the_pattern_does_not_trip(tmp_path):
    tree = _tree(tmp_path, {_VALUATION_MODULE: _PROSE})
    result = _run(tree, _paths_file(tmp_path, _row(_VALUATION_MODULE)))
    assert result.returncode == 0, result.stdout + result.stderr


# --- the path list fails closed ---------------------------------------------
def test_an_empty_path_list_fails_closed(tmp_path):
    tree = _tree(tmp_path, {_VALUATION_MODULE: _CLEAN_SITE})
    result = _run(tree, _paths_file(tmp_path, "# comment only\n"))
    assert result.returncode != 0, result.stdout + result.stderr
    assert "declares no valuation path" in result.stderr, result.stderr


def test_a_path_row_without_a_justification_fails(tmp_path):
    tree = _tree(tmp_path, {_VALUATION_MODULE: _CLEAN_SITE})
    result = _run(tree, _paths_file(tmp_path, _row(_VALUATION_MODULE, justification="short")))
    assert result.returncode != 0, result.stdout + result.stderr
    assert "carries no justification" in result.stderr, result.stderr


def test_a_path_entry_naming_an_absent_module_fails_closed(tmp_path):
    tree = _tree(tmp_path, {_VALUATION_MODULE: _CLEAN_SITE})
    missing = "rust/crates/fixture-crate/src/missing.rs"
    result = _run(tree, _paths_file(tmp_path, _row(missing)))
    assert result.returncode != 0, result.stdout + result.stderr
    assert "does not exist" in result.stderr, result.stderr


def test_the_paths_still_hold_every_defect_history_module():
    entries = _gate().load_paths(_PATHS)
    declared = {entry.path for entry in entries}
    for required in _DEFECT_HISTORY_PATHS:
        assert required in declared, (
            f"{required} left the valuation paths; the masked-value defect history puts it there"
        )


def test_the_gate_is_declared_in_the_registry():
    registry = tomllib.loads(_REGISTRY.read_text(encoding="utf-8"))
    gate = next(entry for entry in registry["gate"] if entry["id"] == _GATE_ID)
    assert gate["entry"] == _ENTRY
    assert gate["data"] == ["scripts/hooks/valuation-paths.txt"]
    assert gate["stage"] == "pre-commit"
    assert gate["scope"] == "tree"
    assert gate["ci_job"] == "python"


def test_the_committed_tree_is_clean():
    result = _run(None, None)
    assert result.returncode == 0, result.stdout + result.stderr
    assert "valuation masked-default gate: clean (" in result.stdout, result.stdout
