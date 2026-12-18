"""The comment-hygiene gate (`scripts/hooks/comment-hygiene.sh`).

# live-invariant gate (ADR-087 D2): watches the live comment surface of the scanned
# file classes against docs/comments.md; not tripwire precedent.

One anchored detector with zero tolerance: a tracker citation, a migration-work-item
label, or a concrete incident label in a scanned source file fails the commit. No
census and no waiver stands behind it, so a matcher that has gone blind reports the
same green as a swept tree -- the GLOSSARY's negative-probe idiom is the gate's red
path:

  * `test_a_synthetic_citation_fails_the_gate` puts one citation in a throwaway tree
    and requires the nonzero exit that names the site.
  * `test_every_retained_shape_fires_on_its_own_red_source` drives every retained
    shape on its own source, so one that stops matching cannot hide behind the
    others.
  * `test_review_owned_narration_passes` and
    `test_review_owned_unresolvable_labels_pass` pin the classes review owns
    instead of the detector: broad past-voice narration and unresolvable labels.
  * `test_legitimate_bare_tokens_pass` pins the word/acronym/opcode/standard
    neighbors of the mixed letter+digit tracker-token shape.
  * `test_dangling_citation_neighbors_pass` and
    `test_deleted_seam_neighbors_pass` pin the valid neighbors of the ratcheted
    residue classes.
  * `test_a_recorded_review_class_hit_passes_and_a_fresh_one_fails`,
    `test_the_ratchet_fails_a_second_copy_of_a_recorded_line`,
    `test_a_missing_ratchet_baseline_refuses`, and
    `test_a_stale_baseline_row_is_reported_without_blocking` prove the residue
    ratchet: existing hits pass only through the checked-in baseline, a new hit
    or count increase fails, and a missing baseline refuses.
  * `test_legitimate_prose_passes` pins the shapes the patterns must not trip on.
  * `test_the_scan_scope_is_the_index_not_the_working_tree` proves the population.
  * `test_a_worktree_deletion_does_not_fail_the_gate` pins the deletion edge: an
    indexed path whose worktree file is gone is dropped before the scan, while a
    staged violation still fails. `test_an_all_deleted_index_refuses_rather_than_walking_the_tree`
    pins the boundary — no surviving path refuses instead of walking the directory.
  * `test_the_trigger_covers_every_scanned_file_class` reconciles the registry
    trigger, the rendered hook line and the script's own enumeration.
  * `test_the_committed_tree_is_clean` runs the real gate over the real tree.

Every banned band below is spelled by concatenation. This module lives under
`tests/`, which the same gate scans, so a literal banned band here would fail the
very gate it probes.
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess  # ruff: ignore[suspicious-subprocess-import]
from pathlib import Path

import pytest

from tests.repo_script import load_script

_REPO_ROOT = Path(__file__).resolve().parents[1]
_HOOK = _REPO_ROOT / "scripts" / "hooks" / "comment-hygiene.sh"
_PREK = _REPO_ROOT / "prek.toml"
_BASH = shutil.which("bash")
assert _BASH is not None, "bash is not installed on PATH"

# The scanned file classes: one definition here, one in the hook's enumeration, one
# in the registry trigger (reconciled by the trigger probe below).
_SCANNED_CLASSES = ("py", "rs", "pyi", "toml", "yml", "yaml", "sh", "sol")

_ID = "ABC" + "123"

# Every shape the detector retains, one source line each. Assembled, never
# spelled: see the module docstring.
_SHAPES = [
    pytest.param("er" + f"go {_ID}", id="ergo-id"),
    pytest.param("er" + f"go task {_ID}", id="ergo-kind-id"),
    pytest.param("ep" + f"ic {_ID}", id="kind-id"),
    pytest.param("RE" + f"D {_ID}", id="red-before-id"),
    pytest.param(f"{_ID} G" + "REEN", id="green-after-id"),
    pytest.param("sli" + "ce 14j", id="migration-slice"),
    pytest.param("sli" + "ce-3b", id="migration-slice-hyphen"),
    pytest.param("Pl" + "an 102", id="migration-plan"),
    pytest.param("pl" + "an-101", id="migration-plan-hyphen"),
    pytest.param("TO" + "DO-e30504ed", id="todo-hex"),
    pytest.param("TO" + "DO(extract-per-family-arms)", id="todo-word"),
    pytest.param("Ep" + "ic A1", id="epic-token"),
    pytest.param("sli" + "ce C4", id="slice-token"),
    pytest.param("Pha" + "se B1", id="phase-letter-digit"),
    pytest.param("pr" + "e-epic", id="epic-prefixed"),
    pytest.param("pos" + "t-epic", id="epic-suffixed"),
    pytest.param("re" + "tired grab", id="incident-retired-artifact"),
    pytest.param("twin-" + "colla" + "pse", id="incident-repair-name"),
    pytest.param("gr" + "ep compat", id="incident-grep-compat"),
    pytest.param("cr" + "ash #42", id="incident-ordinal"),
    pytest.param("RE" + "D placeholders", id="incident-gate-placeholder"),
    pytest.param("SIM" + "PIPE2 M2", id="round-pipeline-digit"),
    pytest.param("SIM" + "PIPE10 M2", id="round-pipeline-multidigit"),
    pytest.param("SIM" + "PIPE T1", id="round-pipeline"),
    pytest.param("VER" + "IFY2 T2", id="round-verify-digit"),
    pytest.param("VER" + "IFY10 T2", id="round-verify-multidigit"),
    pytest.param("spi" + "ke finding Q1", id="finding-spike"),
    pytest.param("spi" + "ke, finding Q3", id="finding-spike-comma"),
    pytest.param("PR" + "G-3", id="plan-prg"),
    pytest.param("FF-" + "T2", id="step-ff-t"),
    pytest.param("LW-" + "T2", id="step-lw-t"),
    pytest.param("[" + "DIAG" + "]", id="diag-tag"),
    pytest.param("[" + "DIAG" + "] newHeads-stall", id="diag-tag-with-subject"),
    pytest.param("x" + ",  )", id="dangling-comma-paren"),
    pytest.param("path " + "— )", id="dangling-emdash-paren"),
    pytest.param("registry " + ".", id="dangling-terminal-period"),
    pytest.param("block.timestamp` " + ").", id="dangling-word-paren"),
    pytest.param("the re" + "vm seam", id="retired-revm-seam"),
    pytest.param("sim::ev" + "m::frame_replay", id="retired-sim-evm-path"),
    pytest.param("BotStateDb::storage_" + "ref", id="retired-storage-ref"),
    pytest.param("fall back to eth_" + "abi", id="retired-eth-abi-fallback"),
    pytest.param("O" + "7RNJD", id="bare-tracker-token"),
]

# Review-owned: the change's voice, which no anchor word separates from live
# present-tense prose. docs/comments.md says review catches these.
_PAST_VOICE = [
    "must " + "STAY",
    "the guard " + "STAYS",
    "the " + "prior constant",
    "deleted in a " + "later slice",
    "this chunk's " + "change",
    "surfaces " + "fixed",
    "was " + "removed",
    "before the " + "fix",
    "post-" + "fix",
    "pre-" + "fix",
    "used to " + "live",
]

# All-letter words, shorter identifiers, commit hashes and structured
# opcode/standard/token-order/version spellings stay out of the mixed
# letter+digit tracker-token shape.
_LEGITIMATE_BARE_TOKENS = [
    "SI" + "GINT",
    "WE" + "TH",
    "SELF" + "DESTRUCT",
    "ABC" + "XYZ",
    "9e8db" + "621e",
    "PUSH" + "20",
    "V2" + "V4V3",
    "TOKEN" + "0",
    "TOKEN" + "1",
    "PEP" + "440",
    "SHA" + "256",
    "EIP" + "155",
]

# Review-owned: labels that resolve to nothing a reader can look up (a probe
# question, a finding ordinal, a change's decision letter, a test unit number).
_UNRESOLVABLE_LABELS = ["Q" + "6", "S" + "12", "unit " + "1316", "deci" + "sion (a)"]

# Prose about the code: data slicing, the call and index forms, an algorithm phase.
_LEGITIMATE_PROSE = [
    "the two-" + "slice intake",
    "pl" + "an(1.5)",
    "pl" + "an[0]",
    "the eager " + "phase 2 ignores it",
    "verif" + "y the reservation exactly once",
    "one " + "pipeline round per block",
    "a latency " + "spike is expected",
]


def _fixture(tmp_path: Path, *lines: str) -> Path:
    """A throwaway tree holding `lines` as one Python module."""
    tree = tmp_path / "tree"
    tree.mkdir()
    body = "".join(f"# {line}\n" for line in lines)
    (tree / "mod.py").write_text(body, encoding="utf-8")
    return tree


def _environment(**overrides: str) -> dict[str, str]:
    """This process's environment with the fixture overrides removed."""
    env = {key: value for key, value in os.environ.items() if key not in {"HCR", "HCR_BASELINE"}}
    env.update(overrides)
    return env


def _run(
    tree: Path,
    *,
    baseline: Path | None = None,
    args: tuple[str, ...] = (),
) -> subprocess.CompletedProcess[str]:
    """Run the real hook over `tree`, its documented fixture-root override."""
    overrides = {"HCR": str(tree)}
    if baseline is not None:
        overrides["HCR_BASELINE"] = str(baseline)
    return subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        [_BASH, str(_HOOK), *args],
        env=_environment(**overrides),
        check=False,
        capture_output=True,
        text=True,
    )


# --- the negative probe: the red path, demonstrated --------------------------


def test_a_synthetic_citation_fails_the_gate(tmp_path: Path) -> None:
    """RED PATH: one citation fails the gate, naming the file and the line."""
    tree = _fixture(tmp_path, "er" + f"go {_ID}")

    result = _run(tree)

    assert result.returncode == 1, result.stdout + result.stderr
    assert "comment-hygiene" in result.stderr, result.stderr
    assert "mod.py:1:" in result.stderr, result.stderr


@pytest.mark.parametrize("band", _SHAPES)
def test_every_retained_shape_fires_on_its_own_red_source(tmp_path: Path, band: str) -> None:
    """Each shape is caught on its own, so a blind shape cannot hide."""
    tree = _fixture(tmp_path, band)

    result = _run(tree)

    assert result.returncode == 1, f"{band!r} went unseen: " + result.stdout + result.stderr
    assert band in result.stderr, result.stderr


def test_a_multiline_string_content_line_opening_like_a_comment_is_a_comment(
    tmp_path: Path,
) -> None:
    """THE LIMIT: the scope test is line-based, not a lexer.

    A multiline string's content line that begins with a comment opener IS read
    as a comment, so a label on it fails the gate. Pinning the behaviour keeps
    the docs honest: the repair for such a site is the ordinary one — keep the
    band out of that line.
    """
    tree = tmp_path / "tree"
    tree.mkdir()
    body = (
        'const LOG: &str = "first line\n'
        "// a content line that opens like a comment (FF-" + "T4)\n"
        'last line";\n'
    )
    (tree / "mod.rs").write_text(body, encoding="utf-8")

    result = _run(tree)

    assert result.returncode == 1, result.stderr
    assert "mod.rs:2:" in result.stderr, result.stderr


def test_a_label_inside_a_string_is_behavior_not_a_comment(tmp_path: Path) -> None:
    """A log string is code: the label in it is behavior, so the gate is silent.

    The comment form of the SAME line fails, which is what proves the scope test
    is the line's opening characters and not the shape.
    """
    tree = tmp_path / "tree"
    tree.mkdir()
    log = 'op_error!("lane died mid-flight (FF-' + 'T4)");'
    (tree / "mod.rs").write_text(f"fn f() {{\n    {log}\n}}\n", encoding="utf-8")

    string_result = _run(tree)

    assert string_result.returncode == 0, string_result.stderr

    (tree / "mod.rs").write_text("// lane died mid-flight (FF-" + "T4)\n", encoding="utf-8")
    comment_result = _run(tree)

    assert comment_result.returncode == 1, comment_result.stderr
    assert "mod.rs:1:" in comment_result.stderr, comment_result.stderr


# --- the classes review owns ------------------------------------------------


def test_review_owned_narration_passes(tmp_path: Path) -> None:
    """Past-voice change narration is review's, not the detector's."""
    tree = _fixture(tmp_path, *_PAST_VOICE)

    result = _run(tree)

    assert result.returncode == 0, result.stderr


def test_legitimate_bare_tokens_pass(tmp_path: Path) -> None:
    """Words, acronyms, opcodes and standard spellings survive the mixed shape."""
    tree = _fixture(tmp_path, *_LEGITIMATE_BARE_TOKENS)

    result = _run(tree)

    assert result.returncode == 0, result.stderr


def test_review_owned_unresolvable_labels_pass(tmp_path: Path) -> None:
    """A label no one can look up is review's, not the detector's."""
    tree = _fixture(tmp_path, *_UNRESOLVABLE_LABELS)

    result = _run(tree)

    assert result.returncode == 0, result.stderr


def test_legitimate_prose_passes(tmp_path: Path) -> None:
    """The narrow shapes leave data slicing, call forms and phases alone."""
    tree = _fixture(tmp_path, *_LEGITIMATE_PROSE)

    result = _run(tree)

    assert result.returncode == 0, result.stderr


def test_dangling_citation_neighbors_pass(tmp_path: Path) -> None:
    """Code-block closers, quoted signatures and spaced math stay prose."""
    tree = tmp_path / "tree"
    tree.mkdir()
    body = (
        "//! )\n"
        "//! ) -> Result<()>;\n"
        "//! ( bI + aI )\n"
        "//! returns ( uint256 )\n"
        "//! See the following:\n"
        "///     ) -> Result<(), DbError> {\n"
    )
    (tree / "mod.rs").write_text(body, encoding="utf-8")

    result = _run(tree)

    assert result.returncode == 0, result.stderr


def test_deleted_seam_neighbors_pass(tmp_path: Path) -> None:
    """Parity pins, negative no-fallback contracts and live names pass."""
    tree = tmp_path / "tree"
    tree.mkdir()
    body = (
        "// Pinned from eth_abi 5.x parity probe.\n"
        "/// Byte-identical to eth_abi.\n"
        "/// Mirrors eth_abi's permissive encoder.\n"
        "/// There is no eth_abi fallback here.\n"
        "//! The evm2 session drives BotStateDb::get_storage.\n"
    )
    (tree / "mod.rs").write_text(body, encoding="utf-8")

    result = _run(tree)

    assert result.returncode == 0, result.stderr


def _write_baseline(path: Path, *rows: str) -> Path:
    """A fixture ratchet baseline with one row per argument."""
    path.write_text("# fixture ratchet\n" + "".join(f"{row}\n" for row in rows), encoding="utf-8")
    return path


def test_a_recorded_review_class_hit_passes_and_a_fresh_one_fails(tmp_path: Path) -> None:
    """A baseline row admits its exact hit; a fresh hit outside it fails."""
    tree = _fixture(tmp_path, "the re" + "vm seam")
    baseline = _write_baseline(tmp_path / "ratchet.txt", "mod.py\t# the re" + "vm seam")

    recorded = _run(tree, baseline=baseline)
    assert recorded.returncode == 0, recorded.stderr

    (tree / "mod.py").write_text(
        "# the re" + "vm seam\n# another re" + "vm seam\n",
        encoding="utf-8",
    )
    fresh = _run(tree, baseline=baseline)
    assert fresh.returncode == 1, fresh.stderr
    assert "mod.py:2:" in fresh.stderr, fresh.stderr
    assert "fresh [retired]" in fresh.stderr, fresh.stderr


def test_the_ratchet_fails_a_second_copy_of_a_recorded_line(tmp_path: Path) -> None:
    """The baseline is a multiset: a duplicate occurrence is a count increase."""
    line = "# the re" + "vm seam"
    tree = _fixture(tmp_path, "the re" + "vm seam")
    baseline = _write_baseline(tmp_path / "ratchet.txt", "mod.py\t" + line)

    (tree / "mod.py").write_text(line + "\n" + line + "\n", encoding="utf-8")
    result = _run(tree, baseline=baseline)

    assert result.returncode == 1, result.stderr
    assert "fresh [retired]" in result.stderr, result.stderr


def test_a_missing_ratchet_baseline_refuses(tmp_path: Path) -> None:
    """An absent baseline is a refusal, not a green over an empty ratchet."""
    tree = _fixture(tmp_path, "the two-" + "slice intake")

    result = _run(tree, baseline=tmp_path / "missing.txt")

    assert result.returncode == 1, result.stderr
    assert "ratchet baseline missing" in result.stderr, result.stderr


def test_a_stale_baseline_row_is_reported_without_blocking(tmp_path: Path) -> None:
    """A baseline row with no live hit is reported for deletion, not a failure."""
    tree = _fixture(tmp_path, "the two-" + "slice intake")
    baseline = _write_baseline(tree / "ratchet.txt", "mod.py\t# gone")

    result = _run(tree, baseline=baseline)

    assert result.returncode == 0, result.stderr
    assert "stale baseline row" in result.stderr, result.stderr


def test_ratchet_rows_prints_candidate_rows(tmp_path: Path) -> None:
    """The maintenance seam prints paste-and-review rows for the current hits."""
    tree = _fixture(tmp_path, "the re" + "vm seam")

    result = _run(tree, args=("--ratchet-rows",))

    assert result.returncode == 0, result.stderr
    assert "mod.py\t# the re" + "vm seam" in result.stdout, result.stdout


def test_an_unlabelled_epic_word_is_prose(tmp_path: Path) -> None:
    """`epic <word>` with no digit is prose; the labelled work item still fails."""
    phrase = "an " + "ep" + "ic feature"
    prose = _fixture(tmp_path, phrase)

    prose_result = _run(prose)

    assert prose_result.returncode == 0, prose_result.stderr

    (tmp_path / "labelled").mkdir()
    band = "Ep" + "ic A1"
    labelled = _fixture(tmp_path / "labelled", band)

    labelled_result = _run(labelled)

    assert labelled_result.returncode == 1, labelled_result.stderr
    assert band in labelled_result.stderr, labelled_result.stderr


# --- the committed tree -----------------------------------------------------


def test_the_committed_tree_is_clean() -> None:
    """The real gate over the real tree: the swept surface stays swept."""
    result = subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        [_BASH, str(_HOOK)],
        cwd=_REPO_ROOT,
        env=_environment(),
        check=False,
        capture_output=True,
        text=True,
    )

    assert result.returncode == 0, result.stderr


# --- scope and trigger ------------------------------------------------------


def _git_fixture(tmp_path: Path) -> Path:
    """A throwaway git checkout the gate certifies in its real (non-HCR) mode.

    Index scope only exists inside a git work tree, so this fixture commits one
    clean source file and returns the checkout.
    """
    repo = tmp_path / "repo"
    (repo / "src").mkdir(parents=True)
    (repo / "src" / "lib.rs").write_text("// nothing to see here\n", encoding="utf-8")
    subprocess.run(["git", "init", "-q", str(repo)], check=True)  # ruff: ignore[subprocess-without-shell-equals-true]  # ruff: ignore[start-process-with-partial-path] -- the binary resolves on PATH exactly as the recipes invoke it
    subprocess.run(["git", "-C", str(repo), "add", "-A"], check=True)  # ruff: ignore[subprocess-without-shell-equals-true, start-process-with-partial-path] -- fixed literal argv, and the binary resolves on PATH exactly as the recipes invoke it
    _commit(repo, "probe fixture")
    return repo


def _commit(repo: Path, message: str) -> None:
    """Commit `repo`'s index under a throwaway identity."""
    subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true] -- fixed literal argv; the process is the subject
        [  # ruff: ignore[start-process-with-partial-path] -- the binary resolves on PATH exactly as the recipes invoke it
            "git",
            "-C",
            str(repo),
            "-c",
            "user.email=probe@example.com",
            "-c",
            "user.name=probe",
            "commit",
            "-qm",
            message,
        ],
        check=True,
    )


def _run_in_repo(repo: Path) -> subprocess.CompletedProcess[str]:
    """Run the hook with HCR unset, so it takes the index-scope path."""
    return subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        [_BASH, str(_HOOK)],
        cwd=repo,
        env=_environment(),
        check=False,
        capture_output=True,
        text=True,
    )


def test_the_scan_scope_is_the_index_not_the_working_tree(tmp_path: Path) -> None:
    """A concurrent lane's untracked work cannot fail this commit; staging it can."""
    repo = _git_fixture(tmp_path)
    violating = repo / "src" / "in_progress.rs"
    violating.write_text("// er" + f"go {_ID}\n", encoding="utf-8")

    untracked = _run_in_repo(repo)
    assert untracked.returncode == 0, untracked.stderr

    subprocess.run(["git", "-C", str(repo), "add", str(violating)], check=True)  # ruff: ignore[subprocess-without-shell-equals-true, start-process-with-partial-path] -- fixed literal argv, and the binary resolves on PATH exactly as the recipes invoke it
    staged = _run_in_repo(repo)
    assert staged.returncode == 1, staged.stderr
    assert "in_progress.rs" in staged.stderr, staged.stderr

    # The registry's declaration has to be the population this test just
    # demonstrated: the scan enumerates git's index, so it is "staged" -- a "tree"
    # declaration would promise untracked files are examined.
    gate = _registry_gate("comment-hygiene")
    assert gate.scope == "staged", (
        f"the gate scans git's index; its registered population is not {gate.scope!r}"
    )
    assert gate.pass_filenames is False
    assert gate.data == ("scripts/hooks/comment-hygiene-ratchet.txt",)
    assert "git ls-files -z --cached" in _HOOK.read_text(encoding="utf-8")


def test_a_worktree_deletion_does_not_fail_the_gate(tmp_path: Path) -> None:
    """An indexed path deleted from the worktree is dropped, not handed to rg."""
    repo = _git_fixture(tmp_path)
    (repo / "src" / "survivor.rs").write_text("// nothing to see here\n", encoding="utf-8")
    subprocess.run(["git", "-C", str(repo), "add", "-A"], check=True)  # ruff: ignore[subprocess-without-shell-equals-true, start-process-with-partial-path] -- fixed literal argv, and the binary resolves on PATH exactly as the recipes invoke it
    _commit(repo, "add a surviving file")

    (repo / "src" / "lib.rs").unlink()

    deleted = _run_in_repo(repo)
    assert deleted.returncode == 0, deleted.stderr

    violating = repo / "src" / "in_progress.rs"
    violating.write_text("// er" + f"go {_ID}\n", encoding="utf-8")
    subprocess.run(["git", "-C", str(repo), "add", str(violating)], check=True)  # ruff: ignore[subprocess-without-shell-equals-true, start-process-with-partial-path] -- fixed literal argv, and the binary resolves on PATH exactly as the recipes invoke it

    staged = _run_in_repo(repo)
    assert staged.returncode == 1, staged.stderr
    assert "in_progress.rs" in staged.stderr, staged.stderr


def test_an_all_deleted_index_refuses_rather_than_walking_the_tree(tmp_path: Path) -> None:
    """No surviving indexed path is an empty scope, never a directory walk."""
    repo = _git_fixture(tmp_path)
    (repo / "src" / "lib.rs").unlink()
    untracked = repo / "untracked.rs"
    untracked.write_text("// er" + f"go {_ID}\n", encoding="utf-8")

    result = _run_in_repo(repo)

    assert result.returncode == 1, result.stderr
    assert "empty scope" in result.stderr, result.stderr
    assert "untracked.rs" not in result.stderr, result.stderr


def _scanned_classes() -> tuple[str, ...]:
    """The class list the hook's own enumeration is built from."""
    script = _HOOK.read_text(encoding="utf-8")
    match = re.search(r"^exts=\((?P<classes>[^)]*)\)$", script, re.MULTILINE)
    assert match is not None, "the hook declares its scanned classes as one `exts=(...)` list"
    return tuple(match.group("classes").split())


def test_the_trigger_covers_every_scanned_file_class() -> None:
    """The pre-commit trigger fires on every class the scan enumerates."""
    gate = _registry_gate("comment-hygiene")
    assert "types_or" not in gate.triggers, gate.triggers
    assert "files" in gate.triggers, gate.triggers
    trigger = re.compile(gate.triggers["files"])

    classes = _scanned_classes()
    assert classes == _SCANNED_CLASSES, classes
    for extension in classes:
        assert trigger.search(f"src/degenbot/probe.{extension}"), f"the trigger skips *.{extension}"
    assert trigger.search("justfile"), "the trigger skips the root justfile"
    assert trigger.search("scripts/hooks/comment-hygiene-ratchet.txt"), (
        "the trigger skips the ratchet baseline"
    )
    assert not trigger.search("docs/gates.md"), "markdown is out of scope"

    # The rendered hook line git actually loads carries the same trigger: a
    # registry the renderer never applied is a trigger that does not fire.
    line = next(
        line
        for line in _PREK.read_text(encoding="utf-8").splitlines()
        if '{ id = "comment-hygiene"' in line
    )
    assert "types_or" not in line, line
    assert gate.triggers["files"] in line, line


def _registry_gate(gate_id: str):
    """The committed registry's (validated) declaration for `gate_id`."""
    gate_registry = load_script("gate_registry", _REPO_ROOT / "scripts" / "gate_registry.py")
    return {gate.id: gate for gate in gate_registry.load(_REPO_ROOT)}[gate_id]
