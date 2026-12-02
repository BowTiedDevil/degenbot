"""The concurrent-soak orchestration script (scripts/concurrent-soak.sh).

One contract per test, each negative-probed against a recording `cargo` stub, so
no capture and no real build is touched:

1. A no-argument run resolves the recipe's stated capture and passes it as
   `--database` inside the locked feature/bin command.
2. `DEGENBOT_SOAK_DATABASE` overrides that default.
3. An explicit `--database PATH` (and `--database=PATH`) suppresses the
   injection: the operator's path is forwarded alone, never duplicated.
4. The forwarded arguments and the `cargo run --locked -p degenbot --features
   soak --bin concurrent_soak` shape are preserved, from the repository root.
5. The justfile's `concurrent-soak` recipe is the script: the capture default
   reaches it as `--default-database`, so the binary itself keeps reading no
   environment.
"""

from __future__ import annotations

import os
import subprocess  # ruff: ignore[suspicious-subprocess-import]
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / "scripts" / "concurrent-soak.sh"
JUSTFILE = REPO_ROOT / "justfile"

CARGO_STUB = """#!/usr/bin/env bash
set -euo pipefail
{
  printf '%s\\n' "${FAKE_CARGO_CWD:-$(pwd)}"
  printf '%s\\n' "$@"
} > "$FAKE_CARGO_LOG"
"""

DEFAULT_DATABASE = "/captures/soak-default.db"
COMMAND = [
    "run",
    "--locked",
    "--manifest-path",
    "rust/Cargo.toml",
    "-p",
    "degenbot",
    "--features",
    "soak",
    "--bin",
    "concurrent_soak",
    "--",
]


def _invoke(tmp_path: Path, argv: list[str], *, env: dict[str, str] | None = None):
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir(exist_ok=True)
    cargo = bin_dir / "cargo"
    cargo.write_text(CARGO_STUB)
    cargo.chmod(0o755)
    log = tmp_path / "cargo.log"
    run_env = dict(os.environ)
    run_env["PATH"] = f"{bin_dir}{os.pathsep}{run_env['PATH']}"
    run_env["FAKE_CARGO_LOG"] = str(log)
    run_env.pop("DEGENBOT_SOAK_DATABASE", None)
    if env:
        run_env.update(env)
    result = subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true] - the stub cargo is the fixture
        [str(SCRIPT), "--default-database", DEFAULT_DATABASE, *argv],
        env=run_env,
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == 0, result.stderr
    recorded = log.read_text().splitlines()
    cwd = recorded[0]
    forwarded = recorded[1:]
    return cwd, forwarded


def test_a_no_argument_run_resolves_the_recipe_capture(tmp_path):
    cwd, forwarded = _invoke(tmp_path, [])
    assert cwd == str(REPO_ROOT)
    assert forwarded == [*COMMAND, "--database", DEFAULT_DATABASE]


def test_the_environment_overrides_the_default_capture(tmp_path):
    _cwd, forwarded = _invoke(
        tmp_path,
        [],
        env={"DEGENBOT_SOAK_DATABASE": "/captures/from-env.db"},
    )
    assert forwarded == [*COMMAND, "--database", "/captures/from-env.db"]


def test_an_explicit_database_suppresses_the_injection(tmp_path):
    _cwd, forwarded = _invoke(tmp_path, ["--database", "/captures/explicit.db", "--seed", "7"])
    assert forwarded == [
        *COMMAND,
        "--database",
        "/captures/explicit.db",
        "--seed",
        "7",
    ]
    assert forwarded.count("--database") == 1


def test_a_joined_database_flag_suppresses_the_injection(tmp_path):
    _cwd, forwarded = _invoke(
        tmp_path,
        ["--database=/captures/joined.db", "--soak-seconds", "5"],
        env={"DEGENBOT_SOAK_DATABASE": "/captures/from-env.db"},
    )
    assert forwarded == [
        *COMMAND,
        "--database=/captures/joined.db",
        "--soak-seconds",
        "5",
    ]


def test_the_just_separator_is_not_forwarded(tmp_path):
    _cwd, forwarded = _invoke(tmp_path, ["--", "--seed", "7", "--soak-seconds", "5"])
    assert forwarded == [
        *COMMAND,
        "--database",
        DEFAULT_DATABASE,
        "--seed",
        "7",
        "--soak-seconds",
        "5",
    ]
    assert forwarded.count("--") == 1, "only cargo's own separator survives"


def test_the_recipe_delegates_its_capture_default_to_the_script():
    justfile = JUSTFILE.read_text()
    recipe = justfile.split("\nconcurrent-soak *args:", 1)
    assert len(recipe) == 2, "the concurrent-soak recipe is declared once"
    body = recipe[1].split("\n\n", 1)[0]
    commands = [
        line.strip()
        for line in body.splitlines()
        if line.strip() and not line.strip().startswith("#")
    ]
    assert commands == ['scripts/concurrent-soak.sh --default-database {{ evidence_db }} "$@"'], (
        "the recipe's one command is the orchestrator, which owns the cargo invocation"
    )
