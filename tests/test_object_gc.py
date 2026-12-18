"""Loose-object housekeeping (`scripts/hooks/object-gc.sh`, `just gc-objects`).

Background: a run staged `rust/target` build output and never committed it,
leaving 139,329 loose objects / 44.5 GiB in `.git/objects`, all unreachable.
`git gc --auto` (fired by a later `git push`) then ran `git repack` ->
`pack-objects` over the pile: 663% CPU, 21.4 GB RSS, delta-compressing 100 MB
ELF binaries, and it never terminated.

The script clears that pile by hand: it removes the unreachable objects with
`git prune --expire=now` (the cheap, reflog-respecting operation — 40 s for
that 44.5 GiB, vs. an unbounded repack), and reports the hard ceiling as a
repack a human must run deliberately. It is housekeeping, not a hook: nothing
runs it automatically, it decides nothing about the tree, and it must never
invoke the repack/pack-objects path that blew up or touch reachable or
reflog-protected objects.
"""

from __future__ import annotations

import os
import shutil
import subprocess  # ruff: ignore[suspicious-subprocess-import]
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / "scripts" / "hooks" / "object-gc.sh"

# Thresholds are env-tunable precisely so the tests can force each decision
# branch on a tiny repo. test_healthy_repo_is_left_untouched runs the defaults.
DEFAULTS = {
    "DEGENBOT_OBJECT_GC_MAX_COUNT": "2000",
    "DEGENBOT_OBJECT_GC_MAX_KIB": "204800",
    "DEGENBOT_OBJECT_GC_HARD_MAX_COUNT": "50000",
    "DEGENBOT_OBJECT_GC_HARD_MAX_KIB": "2097152",
}


def _git_executable() -> str:
    """Absolute path to git (S607: never launch a bare name off PATH)."""
    exe = shutil.which("git")
    assert exe is not None, "git is not installed on PATH"
    return exe


def _git(repo: Path, *args: str) -> str:
    return subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        [_git_executable(), "-C", str(repo), *args],
        check=True,
        capture_output=True,
        text=True,
    ).stdout


def _make_repo(tmp_path: Path) -> Path:
    repo = tmp_path / "repo"
    repo.mkdir()
    _git(repo, "init", "-q")
    _git(repo, "config", "user.email", "gc-housekeeping@example.invalid")
    _git(repo, "config", "user.name", "gc housekeeping")
    (repo / "tracked.txt").write_text("hello\n")
    _git(repo, "add", "tracked.txt")
    _git(repo, "commit", "-q", "-m", "test: seed")
    return repo


def _count_objects(repo: Path) -> dict[str, int]:
    stats: dict[str, int] = {}
    for line in _git(repo, "count-objects", "-v").splitlines():
        key, _, value = line.partition(":")
        if key in {"count", "size", "garbage"}:
            stats[key] = int(value.strip())
    return stats


def _loose_object_files(repo: Path) -> set[str]:
    objects = repo / ".git" / "objects"
    return {
        entry.name
        for fanout in objects.iterdir()
        if fanout.is_dir() and len(fanout.name) == 2
        for entry in fanout.iterdir()
    }


def _add_unreachable_blobs(repo: Path, tmp_path: Path, count: int) -> None:
    """Write loose blobs that no ref, index, or reflog can reach."""
    blob = tmp_path / "junk.bin"
    for index in range(count):
        blob.write_bytes(b"unreachable-junk-" + str(index).encode() * 128)
        _git(repo, "hash-object", "-w", str(blob))


def _run_script(
    repo: Path,
    *,
    use_defaults: bool = True,
    extra_env: dict[str, str] | None = None,
    **overrides: str,
) -> subprocess.CompletedProcess[str]:
    env = {
        key: value for key, value in os.environ.items() if not key.startswith("DEGENBOT_OBJECT_GC_")
    }
    if use_defaults:
        env.update(DEFAULTS)
    env.update(overrides)
    if extra_env is not None:
        env.update(extra_env)
    return subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        [str(SCRIPT)],
        cwd=repo,
        env=env,
        check=False,
        capture_output=True,
        text=True,
    )


def test_healthy_repo_is_left_untouched(tmp_path: Path) -> None:
    repo = _make_repo(tmp_path)
    before = _loose_object_files(repo)

    # No overrides: this is the script's own built-in threshold set, which is
    # what a manual run uses (a healthy repo must never be touched by it).
    result = _run_script(repo, use_defaults=False)

    assert result.returncode == 0, result.stderr
    assert _loose_object_files(repo) == before
    assert "prun" not in result.stdout.lower()


def test_prunes_unreachable_objects_above_soft_threshold(tmp_path: Path) -> None:
    repo = _make_repo(tmp_path)
    _add_unreachable_blobs(repo, tmp_path, 25)
    assert _count_objects(repo)["count"] > 20

    result = _run_script(repo, DEGENBOT_OBJECT_GC_MAX_COUNT="5")

    assert result.returncode == 0, result.stderr
    assert _count_objects(repo)["count"] <= 5
    # The cleanup is surgical: history, refs, and the work tree are untouched.
    assert "test: seed" in _git(repo, "log", "--oneline")
    _git(repo, "cat-file", "-e", "HEAD^{commit}")
    assert not _git(repo, "status", "--porcelain")


def test_reachable_objects_survive_a_forced_prune(tmp_path: Path) -> None:
    repo = _make_repo(tmp_path)
    tracked = repo / "tracked.txt"
    tracked.write_text("updated\n")
    _git(repo, "add", "tracked.txt")
    _git(repo, "commit", "-q", "-m", "test: second")
    head = _git(repo, "rev-parse", "HEAD").strip()

    # Thresholds of 0 force the prune branch; every remaining object is
    # reachable, so the housekeeping must leave all of them alone.
    result = _run_script(repo, DEGENBOT_OBJECT_GC_MAX_COUNT="0", DEGENBOT_OBJECT_GC_MAX_KIB="0")

    assert result.returncode == 0, result.stderr
    assert _git(repo, "rev-parse", "HEAD").strip() == head
    _git(repo, "cat-file", "-e", f"{head}^{{tree}}")
    assert not _git(repo, "status", "--porcelain")
    assert tracked.read_text() == "updated\n"


def test_a_missing_count_objects_field_fails_with_a_named_diagnostic(
    tmp_path: Path,
) -> None:
    repo = _make_repo(tmp_path)
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    fake_git = bin_dir / "git"
    real_git = _git_executable()
    fake_git.write_text(
        "#!/usr/bin/env sh\n"
        'if [ "$1" = "count-objects" ]; then\n'
        '  printf "count: not-a-number\\nsize: 12\\ngarbage: 0\\n"\n'
        "  exit 0\n"
        "fi\n"
        f'exec "{real_git}" "$@"\n',
        encoding="utf-8",
    )
    fake_git.chmod(0o755)

    result = _run_script(
        repo,
        extra_env={"PATH": f"{bin_dir}:{os.environ.get('PATH', '')}"},
    )

    assert result.returncode != 0
    assert "object-gc" in result.stderr, result.stderr
    assert "count-objects" in result.stderr, result.stderr
    assert "not-a-number" in result.stderr, result.stderr
    assert "integer expression expected" not in result.stderr, result.stderr


def test_the_hard_ceiling_names_the_repack_a_human_must_run(tmp_path: Path) -> None:
    repo = _make_repo(tmp_path)

    result = _run_script(
        repo,
        DEGENBOT_OBJECT_GC_MAX_COUNT="0",
        DEGENBOT_OBJECT_GC_HARD_MAX_COUNT="0",
    )

    assert result.returncode == 1
    output = (result.stdout + result.stderr).lower()
    assert "repack" in output
    assert "prune" in output or "reachable" in output
    # Housekeeping reports what a person must do; it holds no push authority.
    assert "push" not in output
