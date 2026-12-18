"""Behavioral tests for target-cache housekeeping preview mode."""

from __future__ import annotations

import os
import subprocess  # ruff: ignore[suspicious-subprocess-import]
import time
from pathlib import Path

REPO_ROOT = Path(__file__).parents[1]
SCRIPT = REPO_ROOT / "scripts" / "gc-target.sh"
OLD_MTIME = time.time() - 10 * 24 * 60 * 60


def _write(path: Path, content: str, *, old: bool = False) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    if old:
        os.utime(path, (OLD_MTIME, OLD_MTIME))
        os.utime(path.parent, (OLD_MTIME, OLD_MTIME))


def _apparent_bytes(path: Path) -> int:
    if path.is_symlink() or not path.is_dir():
        return path.lstat().st_size
    return path.lstat().st_size + sum(_apparent_bytes(child) for child in path.iterdir())


def _snapshot(root: Path) -> dict[Path, bytes | None]:
    return {
        path.relative_to(root): None if path.is_dir() else path.read_bytes()
        for path in sorted(root.rglob("*"))
    }


def _fields(output: str, key: str) -> list[str]:
    return [line.split("=", 1)[1] for line in output.splitlines() if line.startswith(f"{key}=")]


def test_dry_run_reports_complete_families_without_deleting(tmp_path: Path) -> None:
    repo = tmp_path / "repo"
    target = repo / "rust" / "target"
    selected = [
        target / "debug" / "incremental",
        target / "debug" / "deps" / "stale",
        target / "dev-debug" / "deps" / "stale",
        target / "rust-analyzer" / "debug" / "incremental",
        target / "llvm-cov-target" / "debug",
        target / "llvm-cov-target" / "rust-1.profraw",
        target / "coverage" / "pyo3-build",
        target / "criterion" / "solver",
        target / "wheels" / "degenbot.whl",
        target / "doc" / "degenbot",
        target / "stubgen-inspect" / "debug",
        target / "lcov.info",
    ]
    for path in selected:
        _write(path, f"artifact:{path.name}\n", old=True)

    _write(target / "maturin" / "libdegenbot_rs.so", "warm extension\n")
    _write(target / "debug" / "fresh", "keep me\n")
    before = _snapshot(repo)

    result = subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        [str(SCRIPT)],
        cwd=REPO_ROOT,
        env={**os.environ, "AGE": "7", "DRY_RUN": "1", "GC_TARGET_DIR": str(target)},
        check=True,
        capture_output=True,
        text=True,
    )

    assert _snapshot(repo) == before
    assert _fields(result.stdout, "action") == ["dry-run"]
    assert _fields(result.stdout, "age-days") == ["7"]
    assert _fields(result.stdout, "reclaimable-bytes") == [
        str(sum(_apparent_bytes(path) for path in selected))
    ]
    assert _fields(result.stdout, "target-size-before-bytes") == _fields(
        result.stdout, "target-size-after-bytes"
    )
    assert _fields(result.stdout, "deleted-paths") == ["0"]

    families = {
        fields[0].split("=", 1)[1]: dict(field.split("=", 1) for field in fields[1:])
        for line in result.stdout.splitlines()
        if line.startswith("family=")
        for fields in [line.split()]
    }
    assert set(families) == {
        "normal-cargo",
        "maturin",
        "coverage",
        "llvm-coverage",
        "criterion",
        "wheels",
        "documentation",
        "stubgen-inspect",
    }
    assert families["maturin"]["policy"] == "protected"
    assert int(families["maturin"]["selected-paths"]) == 0
    assert int(families["normal-cargo"]["reclaimable-bytes"]) > 0
    for family in (
        "coverage",
        "llvm-coverage",
        "criterion",
        "wheels",
        "documentation",
        "stubgen-inspect",
    ):
        assert int(families[family]["size-bytes"]) > 0
        assert int(families[family]["reclaimable-bytes"]) > 0

    protected = _fields(result.stdout, "protected")
    assert any(path.endswith("/rust/target/maturin") for path in protected)


def test_cargo_unit_layout_is_swept_and_duplicate_binaries_are_kept_newest(
    tmp_path: Path,
) -> None:
    """Cargo 1.100 keeps units under build/<crate>/<hash>/{out,fingerprint}.

    A unique unit (even an old one) stays because it is warm cache the next
    build reuses; only duplicate large variants are deduped in favor of the
    newest, and a per-run sqlite maintenance lock at the target root is swept.
    """
    repo = tmp_path / "repo"
    target = repo / "rust" / "target"
    stale_unit = target / "debug" / "build" / "demo" / "aaaaaaaaaaaaaaaa"
    fresh_unit = target / "debug" / "build" / "demo" / "bbbbbbbbbbbbbbbb"
    dup_old_unit = target / "debug" / "build" / "demo" / "cccccccccccccccc"
    dup_new_unit = target / "debug" / "build" / "demo" / "dddddddddddddddd"
    stale_artifact = stale_unit / "out" / "stale_tool-aaaaaaaaaaaaaaaa"
    fresh_artifact = fresh_unit / "out" / "fresh_tool-bbbbbbbbbbbbbbbb"
    dup_old_artifact = dup_old_unit / "out" / "dupbin-cccccccccccccccc"
    dup_new_artifact = dup_new_unit / "out" / "dupbin-dddddddddddddddd"
    lock = target / "degenbot-crawl-boot-1-ThreadId(2).sqlite.maintenance.lock"

    _write(stale_artifact, "stale\n", old=True)
    _write(fresh_artifact, "fresh\n")
    _write(lock, "", old=True)
    for unit, artifact, age_seconds in (
        (dup_old_unit, dup_old_artifact, 1000),
        (dup_new_unit, dup_new_artifact, 0),
    ):
        artifact.parent.mkdir(parents=True, exist_ok=True)
        with artifact.open("wb") as handle:
            handle.truncate(11 * 1024 * 1024)
        os.utime(
            artifact,
            (time.time() - age_seconds, time.time() - age_seconds),
        )
        os.utime(unit, (time.time() - age_seconds, time.time() - age_seconds))

    before = _snapshot(repo)
    dry = subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        [str(SCRIPT)],
        cwd=REPO_ROOT,
        env={**os.environ, "AGE": "7", "DRY_RUN": "1", "GC_TARGET_DIR": str(target)},
        check=True,
        capture_output=True,
        text=True,
    )
    assert _snapshot(repo) == before
    assert int(_fields(dry.stdout, "reclaimable-bytes")[0]) > 0

    result = subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        [str(SCRIPT)],
        cwd=REPO_ROOT,
        env={**os.environ, "AGE": "7", "GC_TARGET_DIR": str(target)},
        check=True,
        capture_output=True,
        text=True,
    )
    assert _fields(result.stdout, "action") == ["cleanup"]
    assert stale_artifact.is_file(), "a unique old unit is warm cache, not litter"
    assert fresh_artifact.is_file()
    assert not dup_old_artifact.exists()
    assert dup_new_artifact.is_file()
    assert not lock.exists()


def test_fresh_incremental_cache_is_kept(tmp_path: Path) -> None:
    repo = tmp_path / "repo"
    target = repo / "rust" / "target"
    fresh = target / "debug" / "incremental"
    fresh.mkdir(parents=True)
    _write(fresh / "session", "active session\n")
    os.utime(fresh, None)

    result = subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        [str(SCRIPT)],
        cwd=REPO_ROOT,
        env={**os.environ, "AGE": "7", "DRY_RUN": "1", "GC_TARGET_DIR": str(target)},
        check=True,
        capture_output=True,
        text=True,
    )

    assert _fields(result.stdout, "reclaimable-bytes") == ["0"]
    family = next(
        line for line in result.stdout.splitlines() if line.startswith("family=normal-cargo ")
    )
    assert dict(part.split("=", 1) for part in family.split())["selected-paths"] == "0"
    assert str(fresh) not in result.stdout
