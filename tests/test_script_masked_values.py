"""Regression tests for masked script defaults fixed in SP-1 chunk B."""

from __future__ import annotations

import os
import subprocess  # ruff: ignore[suspicious-subprocess-import]
import sys
from pathlib import Path

import pytest

from tests.repo_script import load_script

_ROOT = Path(__file__).resolve().parents[1]
_ORACLES = _ROOT / "scripts" / "oracles"


def _oracle(name: str):
    if str(_ORACLES) not in sys.path:
        sys.path.insert(0, str(_ORACLES))
    return load_script(name, _ORACLES / f"{name}.py")


def test_balancer_mul_down_refuses_uint256_overflow(monkeypatch: pytest.MonkeyPatch) -> None:
    module = _oracle("balancer_fixed_point_reference")
    max_uint = (1 << 256) - 1
    with pytest.raises(module.EVMRevertError, match="MUL_OVERFLOW"):
        module.mul_down(max_uint, 10**18 + 1)


def test_balancer_weighted_in_given_out_refuses_negative_ratio(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module = _oracle("balancer_weighted_math_reference")
    monkeypatch.setattr(module, "pow_up", lambda *_args, **_kwargs: 0)
    with pytest.raises(module.EVMRevertError, match="SUB_OVERFLOW"):
        module._calc_in_given_out(10**18, 10**18, 5 * 10**17, 5 * 10**17, 1)


def test_camelot_non_convergence_reverts(monkeypatch: pytest.MonkeyPatch) -> None:
    module = _oracle("camelot_reference")
    monkeypatch.setattr(module, "f_camelot", lambda *_args: 0)
    monkeypatch.setattr(module, "solidly_calc_d", lambda *_args: 1)
    with pytest.raises(module.EVMRevertError, match="Failed to converge"):
        module.get_y_camelot(1, 10**18, 10**18)


def test_readme_cassette_projection_refuses_zero_timestamp() -> None:
    module = load_script("record_readme_cassette", _ROOT / "scripts" / "record_readme_cassette.py")
    entries = [
        (
            "eth_call",
            [{"to": "0x1111111111111111111111111111111111111111", "data": "0x"}, "0x64"],
            {"result": "0x01"},
        )
    ]
    with pytest.raises(ValueError, match="timestamp"):
        module._project(entries)


def test_toolchain_tier_refuses_missing_msrv(tmp_path: Path) -> None:
    root = tmp_path / "repo"
    (root / "scripts").mkdir(parents=True)
    (root / "rust").mkdir()
    (root / "scripts" / "toolchain_tier.sh").write_bytes(
        (_ROOT / "scripts" / "toolchain_tier.sh").read_bytes()
    )
    (root / "rust-toolchain.toml").write_text('channel = "1.100.1"\n', encoding="utf-8")
    (root / "rust" / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    rustc = bin_dir / "rustc"
    rustc.write_text('#!/bin/sh\necho "rustc 1.100.1"\n', encoding="utf-8")
    rustc.chmod(0o755)
    env = {**os.environ}
    env["PATH"] = f"{bin_dir}:{env.get('PATH', '')}"
    result = subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true]
        ["/bin/bash", str(root / "scripts" / "toolchain_tier.sh")],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == 1, result.stdout + result.stderr
    assert "rust-version" in result.stderr
