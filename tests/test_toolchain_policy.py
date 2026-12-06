"""The Rust toolchain policy surfaces, cross-checked against their authorities.

ADR-116 has the devcontainer run Fedora's Rust from dnf instead of a
rustup-managed stream — un-pinned, so it tracks the distro — while
`rust-toolchain.toml` keeps pinning the reference channel that CI and release
install. The workflow pins are proven here against the declarations they must
track: `rust/Cargo.toml`'s rust-version (the MSRV floor) and
`rust-toolchain.toml`'s channel (the reference).
"""

from __future__ import annotations

import pathlib
import re

_ROOT = pathlib.Path(__file__).resolve().parents[1]

_DNF_RUST_STACK = ("rust", "cargo", "clippy", "rustfmt", "rust-src")


def _msrv_floor() -> str:
    """The workspace rust-version as an exact rustc release (X.Y -> X.Y.0)."""
    declared = re.search(
        r'^rust-version = "([^"]+)"$', (_ROOT / "rust" / "Cargo.toml").read_text(), re.MULTILINE
    )
    assert declared is not None
    msrv = declared.group(1)
    return msrv if msrv.count(".") == 2 else f"{msrv}.0"


def _channel() -> str:
    declared = re.search(
        r'^channel = "([^"]+)"$', (_ROOT / "rust-toolchain.toml").read_text(), re.MULTILINE
    )
    assert declared is not None
    return declared.group(1)


def test_the_devcontainer_installs_the_rust_stack_unpinned() -> None:
    """The devcontainer's Rust comes from dnf with no version pins, so it bumps with the distro."""
    dockerfile = (_ROOT / ".devcontainer" / "Dockerfile").read_text()
    installed = set(
        re.findall(r"^\s+(rust|cargo|clippy|rustfmt|rust-src)\s*\\?$", dockerfile, re.MULTILINE)
    )

    assert installed == set(_DNF_RUST_STACK)


def test_every_workflow_toolchain_pin_is_the_reference_channel_or_the_floor() -> None:
    """A workflow pin names the reference channel or the MSRV floor; both appear."""
    pins = set()
    for workflow in ("ci.yml", "release.yml"):
        text = (_ROOT / ".github" / "workflows" / workflow).read_text()
        pins.update(re.findall(r"^\s+(?:rust-)?toolchain: (\S+)$", text, re.MULTILINE))

    assert pins == {_channel(), _msrv_floor()}
