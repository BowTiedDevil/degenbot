"""The devcontainer post-create is loud, but never fatal.

Container creation must come up in ANY repository state. `post-create.sh`
wires the workspace-dependent pieces (container venv, locked deps, the dev
extension build, git hooks), and those fail whenever the working tree does not
compile — the normal state of a tree under edit. A failed step must therefore
block nothing: the script reports it and exits 0, so `devcontainer up` (and
VSCode's Reopen in Container) completes. Two things must NOT be swallowed: the
report itself, and the start marker the rebuild watchdog keys on to tell
"provisioning began" from the devcontainers/cli#1236 hang — the marker must be
down before any repo-dependent step, or a broken tree looks like the hang.
"""

from __future__ import annotations

import os
import pathlib
import shutil
import subprocess  # ruff: ignore[suspicious-subprocess-import] -- trusted argv-list call

_ROOT = pathlib.Path(__file__).resolve().parents[1]
_SCRIPT = _ROOT / ".devcontainer" / "post-create.sh"


def _bash() -> str:
    """Absolute path to bash (S607: never launch a bare name off PATH)."""
    exe = shutil.which("bash")
    assert exe is not None, "bash is not installed on PATH"
    return exe


def _write_stub(bin_dir: pathlib.Path, name: str, body: str) -> None:
    stub = bin_dir / name
    stub.write_text("#!/usr/bin/env bash\n" + body)
    stub.chmod(0o755)


def _run_post_create(tmp_path: pathlib.Path, stub_body: str) -> subprocess.CompletedProcess[str]:
    """Run post-create.sh with `uv`/`just`/`sudo` stubbed to `stub_body`."""
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    marker_probe = (
        'if [ ! -e "$TMPDIR/degenbot-post-create-started" ]; then '
        "echo MARKER-MISSING-AT-REPO-STEP; fi\n"
    )
    for name in ("uv", "just"):
        _write_stub(bin_dir, name, marker_probe + stub_body)
    _write_stub(bin_dir, "sudo", "exit 0\n")
    env = {
        **os.environ,
        "PATH": f"{bin_dir}:{os.environ['PATH']}",
        "HOME": str(tmp_path / "home"),
        "TMPDIR": str(tmp_path),
        "UV_PROJECT_ENVIRONMENT": str(tmp_path / "venv"),
    }
    return subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        [_bash(), str(_SCRIPT)], env=env, capture_output=True, text=True, check=False
    )


def test_post_create_reports_repo_step_failures_without_failing_the_create(tmp_path):
    """A tree that does not build fails the workspace steps, never the create.

    Every stubbed repo step fails (as a non-compiling tree makes them); the
    script must still exit 0 — while naming the failures loudly and having put
    the watchdog marker down before the first repo-dependent step ran.
    """
    result = _run_post_create(tmp_path, 'echo "$0 $*" >> "$TMPDIR/steps"; exit 1\n')
    output = result.stdout + result.stderr

    assert result.returncode == 0, output
    assert "MARKER-MISSING-AT-REPO-STEP" not in output, output
    assert (tmp_path / "degenbot-post-create-started").exists()
    assert "POST-CREATE INCOMPLETE" in output, output
    # The rerun path is named: a report without the fix command is a shrug.
    assert "just bootstrap" in output, output


def test_post_create_reports_all_steps_complete_when_the_repo_is_well(tmp_path):
    """The green path is reported as green — silence would be ambiguous."""
    result = _run_post_create(tmp_path, 'echo "$0 $*" >> "$TMPDIR/steps"; exit 0\n')
    output = result.stdout + result.stderr

    assert result.returncode == 0, output
    assert "POST-CREATE INCOMPLETE" not in output, output
    assert (tmp_path / "degenbot-post-create-started").exists()
    steps = (tmp_path / "steps").read_text()
    assert "uv venv" in steps, steps
    assert "bootstrap" in steps, steps
    assert "setup-git-hooks" in steps, steps
