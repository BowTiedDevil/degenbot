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

import os
import select
import shutil
import signal
import sqlite3
import subprocess  # ruff: ignore[suspicious-subprocess-import]
import sys
import time
from pathlib import Path

from degenbot.db import db_schema_version, db_upgrade_database


def _console_executable() -> list[str]:
    """The installed console script (what ``uv run degenbot`` runs)."""
    exe = shutil.which("degenbot")
    assert exe is not None, "the 'degenbot' console script is not installed on PATH"
    return [exe]


def _read_until(fd: int, needle: bytes, timeout: float = 120.0) -> bytes:
    """Read ``fd`` until ``needle`` appears (a console prompt has no newline)."""
    buffer = b""
    deadline = time.monotonic() + timeout
    while needle not in buffer:
        remaining = deadline - time.monotonic()
        assert remaining > 0, f"the console never printed {needle!r}: {buffer!r}"
        ready, _, _ = select.select([fd], [], [], min(remaining, 0.5))
        if not ready:
            continue
        chunk = os.read(fd, 4096)
        assert chunk, f"the console exited before printing {needle!r}: {buffer!r}"
        buffer += chunk
    return buffer


def _drain(fd: int) -> bytes:
    """Read ``fd`` to EOF."""
    buffer = b""
    while chunk := os.read(fd, 65536):
        buffer += chunk
    return buffer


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
        connection.execute(f"UPDATE {_STAMP_TABLE} SET schema_version = 1")  # ruff: ignore[hardcoded-sql-expression] -- internal table name; no user input reaches the query
    connection.close()
    return db_path


def _stamp(db_path: Path) -> int:
    connection = sqlite3.connect(db_path)
    try:
        return int(connection.execute(f"SELECT schema_version FROM {_STAMP_TABLE}").fetchone()[0])  # ruff: ignore[hardcoded-sql-expression] -- internal table name; no user input reaches the query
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


def test_a_consumed_interrupt_is_the_consoles_verdict_not_a_host_traceback(tmp_path: Path) -> None:
    """A Ctrl+C the console consumed never resurfaces as a CPython traceback.

    The console installs the process's SIGINT handler for the run, and the
    handler it chains is CPython's: an interrupt the console already rendered
    must not arrive a second time as a ``KeyboardInterrupt`` that overrides the
    run's exit code. ``database reset`` blocks on its confirmation prompt, which
    is a live console window, so the interrupt is consumed there; the closed pipe
    then declines and the arm's own refusal is what the operator sees.
    """
    db_path = tmp_path / "interrupt.db"
    db_upgrade_database(str(db_path))

    proc = subprocess.Popen(  # ruff: ignore[subprocess-without-shell-equals-true]
        [*_console_executable(), "--database", str(db_path), "database", "reset"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    assert proc.stdin is not None
    assert proc.stdout is not None
    assert proc.stderr is not None
    # Read stdout by fd, never through the pipe object: the prompt has no
    # newline, so the buffered stream would swallow it.
    stdout_fd = proc.stdout.fileno()
    try:
        prompt = _read_until(stdout_fd, b"[y/N]")
        os.kill(proc.pid, signal.SIGINT)
        proc.stdin.close()
        returncode = proc.wait(timeout=120)
        stdout = prompt + _drain(stdout_fd)
        stderr = proc.stderr.read().decode()
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=60)
        proc.stdout.close()
        proc.stderr.close()

    assert "Traceback" not in stderr, stderr
    assert "KeyboardInterrupt" not in stderr, stderr
    assert returncode == 1, (returncode, stdout, stderr)
    assert "Aborted!" in stderr, stderr
