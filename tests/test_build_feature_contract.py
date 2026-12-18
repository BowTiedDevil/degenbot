"""Repository gate for the Python/Rust build feature contract.

The package build must use the binding's declared Cargo defaults. Development
profiling and observability features are selected only through the canonical
``dev-features`` alias used by the local bootstrap path.
"""

from __future__ import annotations

import re
import tomllib
from pathlib import Path

import degenbot

REPO_ROOT = Path(__file__).parents[1]
BINDING_MANIFEST = REPO_ROOT / "rust/crates/shells/degenbot-python/Cargo.toml"
DEVELOPMENT_FEATURES = [
    "pyo3/extension-module",
    "degenbot-bot/hotpath",
    "degenbot-bot/hotpath-prometheus",
    "degenbot-pools/hotpath",
    # The system allocator is the development default; allocator-ctrl and
    # mimalloc are explicit A/B opt-ins, not part of the canonical alias.
    "otel",
]


def test_python_package_build_uses_release_equivalent_defaults() -> None:
    pyproject = tomllib.loads((REPO_ROOT / "pyproject.toml").read_text(encoding="utf-8"))
    binding = tomllib.loads(BINDING_MANIFEST.read_text(encoding="utf-8"))

    assert "features" not in pyproject["tool"]["maturin"]
    assert "dev-features" not in binding["features"].get("default", [])


def test_evm2_jit_is_an_explicit_opt_in_not_a_target_scope() -> None:
    """Default/workspace builds must not pull LLVM 23; JIT is an opt-in feature."""
    manifests = [
        BINDING_MANIFEST,
        REPO_ROOT / "rust/crates/facade/degenbot/Cargo.toml",
    ]
    for path in manifests:
        manifest = tomllib.loads(path.read_text(encoding="utf-8"))
        assert "evm2-jit" in manifest["features"], path
        assert "evm2-jit" not in manifest["features"].get("default", []), path
        target_deps = [
            dependency
            for target in manifest.get("target", {}).values()
            for dependency in target.get("dependencies", {}).values()
        ]
        assert not any(
            "evm2-jit" in dependency.get("features", []) for dependency in target_deps
        ), f"{path} must not enable evm2-jit through a target-scoped dependency"


def test_linux_extension_builds_enable_jit_explicitly() -> None:
    script = (REPO_ROOT / "scripts/build_extension.sh").read_text(encoding="utf-8")
    release = (REPO_ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")

    assert 'if [ "$(uname -s)" = "Linux" ]' in script
    assert 'jit_feature=",evm2-jit"' in script
    assert 'maturin develop --features "dev-features${jit_feature}"' in script
    assert 'maturin build --features "dev-features${jit_feature}"' in script
    assert release.count('features: "--features pyo3/extension-module,evm2-jit"') == 2
    assert 'features: "--features pyo3/extension-module"' in release


def test_only_the_wheel_job_provisions_llvm_and_python_matrix_is_trimmed() -> None:
    ci = (REPO_ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")

    assert ci.count("- uses: ./.github/actions/llvm23") == 1
    assert '          - "3.13"' not in ci
    assert '          - "3.14"' not in ci
    assert '          - "3.15.2"' in ci


def test_development_features_have_one_canonical_alias() -> None:
    binding = tomllib.loads(BINDING_MANIFEST.read_text(encoding="utf-8"))
    justfile = (REPO_ROOT / "justfile").read_text(encoding="utf-8")
    build_script = (REPO_ROOT / "scripts/build_extension.sh").read_text(encoding="utf-8")

    assert binding["features"]["dev-features"] == DEVELOPMENT_FEATURES
    assert "uv sync --locked --dev --no-install-project" in justfile
    # The canonical dev-feature install lives in the shared build primitive
    # (scripts/build_extension.sh), which `just dev` and coverage route through.
    expected = 'uv run --no-sync maturin develop --features "dev-features${jit_feature}"'
    assert expected in build_script
    cargo_check = (
        "cargo check --locked -p degenbot_rs --all-targets --manifest-path "
        "rust/Cargo.toml --features dev-features"
    )
    assert cargo_check in justfile


def test_extension_builds_do_not_override_the_repo_rustflags() -> None:
    """RUSTFLAGS in the environment replaces .cargo/config.toml rustflags.

    The config already supplies tokio_unstable (and the container's lld linker
    flag); setting RUSTFLAGS in the develop/wheel paths would fork a parallel
    artifact universe and drop the linker.
    """
    script = (REPO_ROOT / "scripts/build_extension.sh").read_text(encoding="utf-8")
    config = (REPO_ROOT / ".cargo/config.toml").read_text(encoding="utf-8")

    assert "tokio_unstable" in config
    for mode in ("develop", "wheel"):
        block = script.split(f"    {mode})", 1)[1].split(";;", 1)[0]
        assert "RUSTFLAGS" not in block, f"{mode} must not set RUSTFLAGS over the repo config"


def test_installed_version_matches_the_cargo_workspace_single_source():
    """The installed dist metadata must equal the Cargo workspace version (ADR-009).

    maturin derives the wheel version from the binding crate's inherited
    `[workspace.package]` version and normalizes it to PEP 440
    (`0.6.0-alpha.15` -> `0.6.0a15`). Drift here means an artifact built from a
    different tree than the one checked out.
    """
    cargo_toml = (Path(__file__).resolve().parents[1] / "rust" / "Cargo.toml").read_text()
    workspace_pkg = cargo_toml[cargo_toml.index("[workspace.package]") :]
    match = re.search(r'^version = "([^"]+)', workspace_pkg, re.MULTILINE)
    assert match, "rust/Cargo.toml has no [workspace.package] version"
    cargo_version = match.group(1)
    normalized = re.sub(
        r"-(alpha|beta|rc)\.",
        lambda m: {"alpha": "a", "beta": "b", "rc": "c"}[m.group(1)],
        cargo_version,
    )
    assert degenbot.__version__ == normalized
