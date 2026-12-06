"""The Rust toolchain policy surfaces, cross-checked against their authorities.

ADR-116 has the devcontainer run the distro's Rust at the workspace MSRV floor
instead of a rustup-managed stream, while `rust-toolchain.toml` keeps pinning
the reference channel that CI and release install. Each half is proven here
against the declaration it must track: `rust/Cargo.toml`'s rust-version (the
floor) and `rust-toolchain.toml`'s channel (the reference).
"""

from __future__ import annotations

import pathlib
import re

_ROOT = pathlib.Path(__file__).resolve().parents[1]

_DNF_RUST_STACK = ("rust", "cargo", "clippy", "rustfmt", "rust-src")


def _version(value: str) -> tuple[int, ...]:
    return tuple(int(part) for part in value.split("."))


def _at_or_above(candidate: str, floor: str) -> bool:
    left, right = _version(candidate), _version(floor)
    width = max(len(left), len(right))
    left += (0,) * (width - len(left))
    right += (0,) * (width - len(right))
    return left >= right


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


def test_the_devcontainer_rust_stack_satisfies_the_msrv() -> None:
    """The devcontainer's dnf Rust is version-pinned and at or above the floor."""
    dockerfile = (_ROOT / ".devcontainer" / "Dockerfile").read_text()
    pinned = re.findall(
        r"^\s+(rust|cargo|clippy|rustfmt|rust-src)-(\d+\.\d+\.\d+)\s*\\?$",
        dockerfile,
        re.MULTILINE,
    )

    assert {package for package, _ in pinned} == set(_DNF_RUST_STACK)
    versions = {version for _, version in pinned}
    assert len(versions) == 1
    assert _at_or_above(versions.pop(), _msrv_floor())


def test_every_workflow_toolchain_pin_is_the_reference_channel_or_the_floor() -> None:
    """A workflow pin names the reference channel or the MSRV floor; both appear."""
    pins = set()
    for workflow in ("ci.yml", "release.yml"):
        text = (_ROOT / ".github" / "workflows" / workflow).read_text()
        pins.update(re.findall(r"^\s+(?:rust-)?toolchain: (\S+)$", text, re.MULTILINE))

    assert pins == {_channel(), _msrv_floor()}
