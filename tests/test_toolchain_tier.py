"""Toolchain tier classification (scripts/toolchain_tier.sh).

The strict tier is the exact reference channel, not a string prefix: a rustc
whose version merely starts with the channel string is portable, not strict.
"""

from __future__ import annotations

import os
import subprocess  # ruff: ignore[suspicious-subprocess-import]
from pathlib import Path

_REPO_ROOT = Path(__file__).resolve().parents[1]
_SCRIPT = _REPO_ROOT / "scripts" / "toolchain_tier.sh"


def _tree(tmp_path: Path, rustc_version: str) -> Path:
    root = tmp_path / "repo"
    (root / "scripts").mkdir(parents=True)
    (root / "rust").mkdir()
    (root / "scripts" / "toolchain_tier.sh").write_bytes(_SCRIPT.read_bytes())
    (root / "rust-toolchain.toml").write_text('channel = "1.100.1"\n', encoding="utf-8")
    (root / "rust" / "Cargo.toml").write_text('rust-version = "1.100"\n', encoding="utf-8")
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    rustc = bin_dir / "rustc"
    rustc.write_text(f'#!/bin/sh\necho "rustc {rustc_version}"\n', encoding="utf-8")
    rustc.chmod(0o755)
    return root


def test_prefix_version_string_is_not_strict(tmp_path: Path) -> None:
    root = _tree(tmp_path, "1.100.10")
    env = {**os.environ}
    env["PATH"] = f"{tmp_path / 'bin'}:{env.get('PATH', '')}"
    result = subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        ["/bin/bash", str(root / "scripts" / "toolchain_tier.sh")],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.stdout.strip() == "portable", result.stdout + result.stderr


def test_exact_reference_version_is_strict(tmp_path: Path) -> None:
    root = _tree(tmp_path, "1.100.1")
    env = {**os.environ}
    env["PATH"] = f"{tmp_path / 'bin'}:{env.get('PATH', '')}"
    result = subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        ["/bin/bash", str(root / "scripts" / "toolchain_tier.sh")],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.stdout.strip() == "strict", result.stdout + result.stderr
