"""The fact-minting fabricated-default tripwire (``scripts/hooks/fact_minting_fallback_gate.py``).

A gate whose matcher has gone blind, or whose zone has been quietly shrunk,
reports the same green a clean tree does, so the red paths are evidence in their
own right -- the recorded two-run probe applied to the boundary:
  * ``test_a_fabricating_fallback_in_a_fact_minting_module_fails_the_gate`` is
    run one: a bare ``unwrap_or(0)`` in a module the zone declares fails the real
    gate and names the file and line.
  * ``test_an_annotated_honest_default_passes`` and
    ``test_a_trailing_marker_annotates_its_own_line`` are run two: the same
    fallback, admitted by one reason line, is green in both spellings.
  * ``test_a_site_outside_the_zone_is_unrestricted`` is the scope control: the
    very source that fails inside the zone is silent outside it, so the zone list
    is the boundary rather than the combinator.
  * ``test_the_three_fallback_spellings_all_fail`` drives ``unwrap_or``,
    ``unwrap_or_else`` and ``unwrap_or_default`` one at a time, and
    ``test_a_mutating_unwrap_or_insert_is_not_a_fallback`` pins the near miss.
  * ``test_a_marker_does_not_reach_across_a_completed_statement``,
    ``test_a_marker_that_annotates_no_fallback_fails`` and
    ``test_a_reasonless_marker_fails`` pin the annotation as per-site: a marker
    cannot cover a second statement, a marker cannot sit idle, and a marker
    cannot carry a token instead of a reason.
  * ``test_a_comment_naming_the_fallback_does_not_trip`` and
    ``test_a_string_literal_naming_the_fallback_does_not_trip`` pin the scope the
    defect's own prose needs -- the tree's doc comments name ``unwrap_or(0)`` at
    length -- and ``test_the_line_numbers_survive_a_line_continuation_string``
    pins the address a finding carries.
  * ``test_an_empty_zone_fails_closed``,
    ``test_a_zone_row_without_a_justification_fails`` and
    ``test_a_zone_entry_naming_an_absent_module_fails_closed`` pin the edges where
    the gate must refuse rather than certify.
  * ``test_the_zone_still_holds_every_defect_history_module`` is the anti-shrink
    ratchet: the modules the defect history names cannot leave the zone without a
    failing test, and ``test_the_gate_is_declared_in_the_registry`` keeps the
    hook, its data file and its stage declared in ``scripts/gates.toml``.
  * ``test_the_committed_tree_is_clean`` runs the real gate over the real tree, so
    a finding here is a site to fix or a reason line to write.
"""

from __future__ import annotations

import subprocess  # ruff: ignore[suspicious-subprocess-import]
import sys
import tomllib
from pathlib import Path

from tests.repo_script import load_script

_REPO_ROOT = Path(__file__).resolve().parents[1]
_GATE = _REPO_ROOT / "scripts" / "hooks" / "fact_minting_fallback_gate.py"
_ZONE = _REPO_ROOT / "scripts" / "hooks" / "fact-minting-zone.txt"
_REGISTRY = _REPO_ROOT / "scripts" / "gates.toml"
_GATE_ID = "fact-minting-fallback"
_ENTRY = "scripts/hooks/fact_minting_fallback_gate.py"

_MINTING_MODULE = "rust/crates/fixture-crate/src/handlers/pool_builder.rs"
_OUTSIDE_MODULE = "rust/crates/fixture-crate/src/handlers/telemetry.rs"
_JUSTIFICATION = "the fixture module mints the chain id every later reader consumes"

# The defect shape, at its smallest: a fallible read whose absence becomes a
# plausible chain id.
_BARE_SITE = """pub fn chain_id(read: Option<u64>) -> u64 {
    read.unwrap_or(0)
}
"""
_NO_SITE = """pub fn chain_id(read: u64) -> u64 {
    read
}
"""

_ANNOTATED = """pub fn base_fee(read: Option<u128>) -> u128 {
    // fact-fallback: a pre-London header carries no base fee, and zero is what it charged
    read.unwrap_or(0)
}
"""

_TRAILING = """pub fn base_fee(read: Option<u128>) -> u128 {
    read.unwrap_or(0) // fact-fallback: a pre-London header charges no base fee at all
}
"""

_ONE_MARKER_TWO_SITES = """pub fn pair(read: Option<u64>) -> (u64, u64) {
    // fact-fallback: an absent override is the zero-fee pool the caller documents
    let fee = read.unwrap_or(0);
    let spacing = read.unwrap_or(0);
    (fee, spacing)
}
"""

_STALE_MARKER = """pub fn chain_id(read: u64) -> u64 {
    // fact-fallback: this reason belongs to a fallback that was deleted
    read
}
"""

_REASONLESS_MARKER = """pub fn chain_id(read: Option<u64>) -> u64 {
    // fact-fallback:
    read.unwrap_or(0)
}
"""

_PROSE = """/// The `unwrap_or(0)` that stood here minted the unix epoch, a real timestamp
/// the ramp interpolation then computed a position from.
pub fn create_timestamp(read: Option<u64>) -> Option<u64> {
    read
}
"""

_MESSAGE = (
    'pub fn message() -> &\'static str {\n    "a bare unwrap_or(0) is banned at this boundary"\n}\n'
)

_BACKSLASH = "\\"
# A Rust string continuation (`\\` then a newline) is one literal over two
# source lines: a lexer that blanks the newline renumbers every finding below it.
_LINE_CONTINUATION = (
    "pub fn message() -> &'static str {\n"
    f'    "the zone names where this {_BACKSLASH}\n'
    'fallback is banned"\n'
    "}\n\n"
    "pub fn chain_id(read: Option<u64>) -> u64 {\n"
    "    read.unwrap_or(0)\n"
    "}\n"
)

_DEFECT_HISTORY_MODULES = (
    "rust/crates/engine/degenbot-bot/src/bot_core/pool_builder",
    "rust/crates/engine/degenbot-bot/src/bot_core/build_register.rs",
    "rust/crates/engine/degenbot-simulation/src/investigation/reconstruct.rs",
    "rust/crates/engine/degenbot-bot/src/arb_engine/probe_quote.rs",
    "rust/crates/engine/degenbot-bot/src/arb_engine/inline_sim.rs",
    "rust/crates/engine/degenbot-bot/src/arb_engine/solve_cycle/mod.rs",
    "rust/crates/engine/degenbot-bot/src/arb_engine/hooked_leg_requote.rs",
    "rust/crates/engine/degenbot-batch-executor/src/session.rs",
)


def _gate():
    return load_script("fact_minting_fallback_gate", _GATE)


def _findings(source: str) -> list[tuple[str, int]]:
    """Every finding in `source`, as `(shape, one-based line)`."""
    gate = _gate()
    return [
        (violation.shape, violation.line) for violation in gate.scan_lines("planted.rs", source)
    ]


def _tree(tmp_path: Path, files: dict[str, str]) -> Path:
    """A throwaway tree holding `files` at their repo-relative paths."""
    tree = tmp_path / "tree"
    for relative, source in files.items():
        path = tree / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(source, encoding="utf-8")
    return tree


def _row(path: str, scope: str = "file", justification: str = _JUSTIFICATION) -> str:
    return f"{path}\t{scope}\t{justification}\n"


def _zone(tmp_path: Path, rows: str) -> Path:
    path = tmp_path / "zone.txt"
    path.write_text(rows, encoding="utf-8")
    return path


def _run(tree: Path | None, zone: Path | None) -> subprocess.CompletedProcess[str]:
    """Run the real gate over `tree` (the repository when None) and `zone`."""
    argv = [sys.executable, str(_GATE)]
    if tree is not None:
        argv += ["--root", str(tree)]
    if zone is not None:
        argv += ["--zone", str(zone)]
    return subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        argv, cwd=_REPO_ROOT, check=False, capture_output=True, text=True
    )


# --- the recorded two-run probe ---------------------------------------------
def test_a_fabricating_fallback_in_a_fact_minting_module_fails_the_gate(tmp_path):
    """Run one: a bare fallback in a zone module fails, naming file and line."""
    tree = _tree(tmp_path, {_MINTING_MODULE: _BARE_SITE})
    result = _run(tree, _zone(tmp_path, _row(_MINTING_MODULE)))
    assert result.returncode == 1, result.stdout + result.stderr
    assert f"{_MINTING_MODULE}:2: unannotated fallback" in result.stderr, result.stderr
    assert "fact-fallback: <why this is not a measurement>" in result.stderr, result.stderr


def test_an_annotated_honest_default_passes(tmp_path):
    """Run two: the same fallback, admitted by one reason line, is green."""
    tree = _tree(tmp_path, {_MINTING_MODULE: _ANNOTATED})
    result = _run(tree, _zone(tmp_path, _row(_MINTING_MODULE)))
    assert result.returncode == 0, result.stdout + result.stderr
    assert "clean (1 file(s) in the zone)" in result.stdout, result.stdout


def test_a_trailing_marker_annotates_its_own_line(tmp_path):
    """The other spelling: the reason rides the fallback's own line."""
    tree = _tree(tmp_path, {_MINTING_MODULE: _TRAILING})
    result = _run(tree, _zone(tmp_path, _row(_MINTING_MODULE)))
    assert result.returncode == 0, result.stdout + result.stderr


# --- the zone is the boundary, not the combinator ---------------------------
def test_a_site_outside_the_zone_is_unrestricted(tmp_path):
    """The identical source is silent in a module the zone does not name."""
    tree = _tree(
        tmp_path,
        {_MINTING_MODULE: _NO_SITE, _OUTSIDE_MODULE: _BARE_SITE},
    )
    result = _run(tree, _zone(tmp_path, _row(_MINTING_MODULE)))
    assert result.returncode == 0, result.stdout + result.stderr


def test_the_three_fallback_spellings_all_fail():
    """Each combinator is a site on its own, so none hides behind the others."""
    for spelling in (".unwrap_or(0)", ".unwrap_or_else(|| 0)", ".unwrap_or_default()"):
        source = f"pub fn fact(read: Option<u64>) -> u64 {{\n    read{spelling}\n}}\n"
        assert _findings(source) == [("unannotated fallback", 2)], spelling


def test_a_mutating_unwrap_or_insert_is_not_a_fallback():
    """An insert mints no value from absence, so it is not this gate's subject."""
    source = (
        "pub fn fill(map: &mut std::collections::HashMap<u64, u64>) {\n"
        "    map.entry(1).or_insert(0);\n"
        "}\n"
    )
    assert _findings(source) == []


# --- the annotation is per site ---------------------------------------------
def test_a_marker_does_not_reach_across_a_completed_statement():
    """One reason covers one statement: the second site still needs its own."""
    assert _findings(_ONE_MARKER_TWO_SITES) == [("unannotated fallback", 4)]


def test_a_marker_that_annotates_no_fallback_fails():
    """A reason left behind by a deleted fallback fails and is named."""
    assert _findings(_STALE_MARKER) == [("stale marker", 2)]


def test_a_reasonless_marker_fails():
    """`// fact-fallback:` is not an allowance; it is a rehearsal of one."""
    shapes = [shape for shape, _line in _findings(_REASONLESS_MARKER)]
    assert shapes == ["marker without a reason", "unannotated fallback"]


# --- the scope prose and literals need --------------------------------------
def test_a_comment_naming_the_fallback_does_not_trip():
    """The defect's own doc prose names the fallback at length; it is not code."""
    assert _findings(_PROSE) == []


def test_a_string_literal_naming_the_fallback_does_not_trip():
    """A message about the fallback is behavior, not a call into it."""
    assert _findings(_MESSAGE) == []


def test_the_line_numbers_survive_a_line_continuation_string():
    """A finding's address stays true across a multi-line string literal."""
    assert _findings(_LINE_CONTINUATION) == [("unannotated fallback", 7)]


# --- fail closed at the edges -----------------------------------------------
def test_an_empty_zone_fails_closed(tmp_path):
    """A zone with no entry certifies nothing, so the gate refuses."""
    tree = _tree(tmp_path, {_MINTING_MODULE: _NO_SITE})
    result = _run(tree, _zone(tmp_path, "# no zone declared yet\n"))
    assert result.returncode != 0
    assert "declares no zone entry" in result.stderr, result.stderr


def test_a_zone_row_without_a_justification_fails(tmp_path):
    """A zone row states why the module is the boundary, or it does not load."""
    tree = _tree(tmp_path, {_MINTING_MODULE: _NO_SITE})
    result = _run(tree, _zone(tmp_path, f"{_MINTING_MODULE}\tfile\tshort\n"))
    assert result.returncode != 0
    assert "carries no justification" in result.stderr, result.stderr


def test_a_zone_entry_naming_an_absent_module_fails_closed(tmp_path):
    """An entry that names nothing in the tree is drift, not an empty scan."""
    tree = _tree(tmp_path, {_MINTING_MODULE: _NO_SITE})
    result = _run(tree, _zone(tmp_path, _row("rust/crates/fixture-crate/src/elsewhere.rs")))
    assert result.returncode != 0
    assert "does not exist" in result.stderr, result.stderr


def test_a_zone_tree_entry_with_no_source_files_fails_closed(tmp_path):
    """A tree row whose directory holds no .rs file certifies nothing: refuse it."""
    tree = _tree(tmp_path, {_MINTING_MODULE: _NO_SITE})
    empty = tree / "rust" / "crates" / "fixture-crate" / "src" / "empty"
    empty.mkdir(parents=True)
    (empty / "README.txt").write_text("not source", encoding="utf-8")
    zone = _zone(
        tmp_path,
        _row(_MINTING_MODULE) + _row("rust/crates/fixture-crate/src/empty", scope="tree"),
    )
    result = _run(tree, zone)
    assert result.returncode != 0
    assert "names no source file" in result.stderr, result.stderr


# --- the committed zone and its wiring --------------------------------------
def test_every_zone_entry_is_a_live_module_with_a_reason():
    """Every declared entry resolves in the real tree and scans at least one file."""
    gate = _gate()
    zone = gate.load_zone(_ZONE)
    assert zone, "the committed zone declares no entry"
    scanned = 0
    for entry in zone:
        assert (_REPO_ROOT / entry.path).exists(), entry.path
        assert len(entry.justification) >= gate.JUSTIFICATION_MIN, entry.path
        files = gate.iter_zone_files(_REPO_ROOT, [entry])
        assert files, entry.path
        scanned += len(files)
    assert scanned >= len(zone)


def test_the_zone_still_holds_every_defect_history_module():
    """The zone cannot be quietly shrunk below the modules the defect history names."""
    declared = {entry.path for entry in _gate().load_zone(_ZONE)}
    for module in _DEFECT_HISTORY_MODULES:
        assert module in declared, f"{module} left the fact-minting zone"


def test_the_gate_is_declared_in_the_registry():
    """The gate is a declared hook over its own data file at the pre-commit stage."""
    registry = tomllib.loads(_REGISTRY.read_text(encoding="utf-8"))
    gates = {gate["id"]: gate for gate in registry["gate"]}
    assert _GATE_ID in gates, sorted(gates)
    declared = gates[_GATE_ID]
    assert declared["entry"] == _ENTRY
    assert declared["stage"] == "pre-commit"
    assert declared["scope"] == "tree"
    assert "scripts/hooks/fact-minting-zone.txt" in declared["data"]


def test_the_committed_tree_is_clean():
    """The real gate over the real tree: a finding is a site to fix or to reason."""
    result = _run(None, None)
    assert result.returncode == 0, result.stdout + result.stderr
