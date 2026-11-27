"""Smoke tests for the Rust-owned console reached through the Python seam
(ADR-051 D3).

The Python console script (``degenbot``, from ``[project.scripts]``) and
``python -m degenbot`` are both five-line passthroughs over
``degenbot._ffi.cli_main``; the argv vocabulary, semantics, prompts, rendering
and exit codes all live in the ``degenbot-cli-core`` / ``degenbot-cli`` pair.
These tests prove the seam is wired: the canonical invocation is the same
command ``uv run degenbot --help`` resolves to.
"""

from __future__ import annotations

import shutil
import sqlite3
import subprocess  # ruff: ignore[suspicious-subprocess-import]
import sys
from pathlib import Path

from degenbot.db import db_schema_version, db_upgrade_database


def _console_executable() -> list[str]:
    """The installed console script (what ``uv run degenbot`` runs)."""
    exe = shutil.which("degenbot")
    assert exe is not None, "the 'degenbot' console script is not installed on PATH"
    return [exe]


def _run(argv: list[str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        argv,
        capture_output=True,
        text=True,
        check=False,
        timeout=120,
    )


def test_console_script_help_lists_command_groups() -> None:
    """``degenbot --help`` exits 0 and lists every command group."""
    proc = _run([*_console_executable(), "--help"])
    assert proc.returncode == 0, proc.stderr
    for group in ("database", "exchange", "pool", "aave", "fleet", "path"):
        assert group in proc.stdout, f"missing group {group!r} in help output"


def test_python_m_degenbot_uses_the_same_seam() -> None:
    """``python -m degenbot --help`` is the same passthrough, same output."""
    proc = _run([sys.executable, "-m", "degenbot", "--help"])
    assert proc.returncode == 0, proc.stderr
    assert "database" in proc.stdout


_STAMP_TABLE = "_degenbot_db_schema_version"


def _stale_rust_owned(tmp_path: Path) -> Path:
    db_path = tmp_path / "stale.db"
    db_upgrade_database(str(db_path))
    connection = sqlite3.connect(db_path)
    with connection:
        connection.execute(f"UPDATE {_STAMP_TABLE} SET schema_version = 1")
    connection.close()
    return db_path


def _stamp(db_path: Path) -> int:
    connection = sqlite3.connect(db_path)
    try:
        return int(connection.execute(f"SELECT schema_version FROM {_STAMP_TABLE}").fetchone()[0])
    finally:
        connection.close()


def test_database_upgrade_migrates_a_stale_schema(tmp_path: Path) -> None:
    """ADR-112 D11: ``database upgrade`` is the explicit, fenced schema
    application — the console migrates a stale Rust-owned file and exits 0."""
    db_path = _stale_rust_owned(tmp_path)

    proc = _run([
        *_console_executable(),
        "--database",
        str(db_path),
        "database",
        "upgrade",
        "--force",
    ])

    assert proc.returncode == 0, (proc.stdout, proc.stderr)
    assert "Migrated the database" in proc.stdout + proc.stderr
    assert _stamp(db_path) == db_schema_version()


def test_console_upgrade_on_a_current_schema_is_a_noop(tmp_path: Path) -> None:
    db_path = tmp_path / "current.db"
    db_upgrade_database(str(db_path))

    proc = _run([
        *_console_executable(),
        "--database",
        str(db_path),
        "database",
        "upgrade",
        "--force",
    ])

    assert proc.returncode == 0, (proc.stdout, proc.stderr)
    assert "already at the current schema" in proc.stdout + proc.stderr


def test_ordinary_open_of_an_unmigrated_db_exits_69(tmp_path: Path) -> None:
    """An ordinary open never migrates: the console refuses with EX_UNAVAILABLE
    and points at the one explicit remedy."""
    db_path = _stale_rust_owned(tmp_path)

    proc = _run([
        *_console_executable(),
        "--database",
        str(db_path),
        "exchange",
        "list",
    ])

    assert proc.returncode == 69, (proc.stdout, proc.stderr)
    output = proc.stdout + proc.stderr
    assert "requires" in output, output
    assert "degenbot database upgrade" in output, output
    assert _stamp(db_path) == 1, "the refusing open wrote nothing"
