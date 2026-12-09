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
    """The devcontainer's Rust comes from dnf with no version pins, so it bumps with the distro.

    The stack is exactly these packages: the editor's language server is deliberately
    not one of them — it rides the extension's own VSIX (ADR-116 D4), so a re-added
    `rust-analyzer` line fails this set equality.
    """
    dockerfile = (_ROOT / ".devcontainer" / "Dockerfile").read_text()
    installed = set(
        re.findall(
            r"^\s+(rust|cargo|clippy|rustfmt|rust-src|rust-analyzer)\s*\\?$",
            dockerfile,
            re.MULTILINE,
        )
    )

    assert installed == set(_DNF_RUST_STACK)


def test_the_editor_runs_the_extensions_matched_bundled_server() -> None:
    """The extension spawns its own bundled server; no distro override, no old-schema shim.

    Extension and server ship as a matched pair in the VSIX, so their config schemas
    agree by construction. The distro pairing drifted (`implicitDrops.enable` is an
    enum in the extension's schema, a boolean in the 1.100.0 server's). The distro
    rust-analyzer package is deliberately not installed: the LSP has one home.
    """
    devcontainer = (_ROOT / ".devcontainer" / "devcontainer.json").read_text()

    assert '"rust-analyzer.server.path":' not in devcontainer
    assert '"rust-analyzer.inlayHints.implicitDrops.enable":' not in devcontainer


def test_the_extension_version_pin_stabilizes_the_vsix_pair() -> None:
    """The extension install is version-pinned, so the matched pair moves together.

    An auto-update is what pulled the 2026-12-07 platform-neutral VSIX — one with no
    bundled server, hence the misleading "we don't ship binaries for your platform
    yet". A deliberate pin closes that race; bump it deliberately, never automatically.
    """
    devcontainer = (_ROOT / ".devcontainer" / "devcontainer.json").read_text()

    assert '"rust-lang.rust-analyzer@0.3.3146"' in devcontainer


def test_every_workflow_toolchain_pin_is_the_reference_channel_or_the_floor() -> None:
    """A workflow pin names the reference channel or the MSRV floor; both appear."""
    pins = set()
    for workflow in ("ci.yml", "release.yml"):
        text = (_ROOT / ".github" / "workflows" / workflow).read_text()
        pins.update(re.findall(r"^\s+(?:rust-)?toolchain: (\S+)$", text, re.MULTILINE))

    assert pins == {_channel(), _msrv_floor()}
