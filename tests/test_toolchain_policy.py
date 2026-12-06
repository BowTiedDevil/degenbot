"""The one Rust version, cross-checked across every surface that names it.

ADR-116 consolidates the repo on one toolchain version: the MSRV floor, Fedora
45's distro Rust in the devcontainer and the same upstream version in CI and
release. A version move is one reviewable diff everywhere, so each surface is
proven here against the floor declared in `rust/Cargo.toml`.
"""

from __future__ import annotations

import pathlib
import re

_ROOT = pathlib.Path(__file__).resolve().parents[1]


def _msrv_floor() -> str:
    """The workspace rust-version as an exact rustc release (X.Y -> X.Y.0)."""
    declared = re.search(
        r'^rust-version = "([^"]+)"$', (_ROOT / "rust" / "Cargo.toml").read_text(), re.MULTILINE
    )
    assert declared is not None
    msrv = declared.group(1)
    return msrv if msrv.count(".") == 2 else f"{msrv}.0"


def test_one_rust_version_across_every_toolchain_surface() -> None:
    floor = _msrv_floor()

    channel = re.search(
        r'^channel = "([^"]+)"$',
        (_ROOT / "rust-toolchain.toml").read_text(),
        re.MULTILINE,
    )
    assert channel is not None
    assert channel.group(1) == floor

    for workflow in ("ci.yml", "release.yml"):
        text = (_ROOT / ".github" / "workflows" / workflow).read_text()
        pins = re.findall(r"^\s+(?:rust-)?toolchain: (\S+)$", text, re.MULTILINE)
        assert pins, workflow
        assert set(pins) == {floor}, workflow

    dockerfile = (_ROOT / ".devcontainer" / "Dockerfile").read_text()
    for package in ("rust", "cargo", "clippy", "rustfmt", "rust-src"):
        assert f"{package}-{floor}" in dockerfile, package
