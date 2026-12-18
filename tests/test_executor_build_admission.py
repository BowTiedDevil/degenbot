from __future__ import annotations

import importlib.util
import json
import subprocess  # ruff: ignore[suspicious-subprocess-import] -- fixtures drive fixed argv
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TOOL = ROOT / "scripts" / "executor_build_admission.py"
RELEASES = Path("rust/crates/foundation/degenbot-executor/releases")
INDEX = RELEASES / "index.json"

TINY_CONTRACT = """
owner: public(immutable(address))


@deploy
def __init__():
    self.owner = msg.sender


@external
def foo() -> uint256:
    return 1
"""


def run_tool(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true] -- fixed argv, no shell
        [sys.executable, str(TOOL), *args],
        cwd=ROOT,
        text=True,
        capture_output=True,
        check=False,
    )


def make_release(root: Path) -> Path:
    package = root / RELEASES / "v2"
    (package / "interfaces").mkdir(parents=True)
    (package / "contract.vy").write_text(TINY_CONTRACT)
    (package / "manifest.json").write_text("{}\n")
    (package / "package.json").write_text(
        json.dumps({
            "release_id": "cmd_executor/2",
            "ordinal": 2,
            "files": [
                f"{RELEASES}/v2/contract.vy",
                f"{RELEASES}/v2/manifest.json",
            ],
        })
    )
    return package


def staging(root: Path) -> Path:
    return root / "staging"


def test_identity_is_canonical_and_self_hashing() -> None:
    first = json.loads(run_tool("identity").stdout)
    second = json.loads(run_tool("identity").stdout)

    assert first == second
    toolchain = first["toolchain"]
    assert set(toolchain) == {"python", "vyper", "codegen", "dists"}
    canonical = json.dumps(toolchain, indent=2, sort_keys=True) + "\n"
    import hashlib

    assert first["toolchain_sha256"] == hashlib.sha256(canonical.encode()).hexdigest()
    assert first["toolchain_sha256"].startswith(first["build_key_hint"])


def test_record_digest_ignores_venv_specific_install_noise() -> None:
    spec = importlib.util.spec_from_file_location("executor_build_admission", TOOL)
    admission = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(admission)
    local = (
        "cbor2/__init__.py,sha256=abc,10\n"
        "cbor2-5.9.0.dist-info/METADATA,sha256=def,20\n"
        "cbor2-5.9.0.dist-info/INSTALLER,sha256=ghi,2\n"
        "../../../bin/cbor2,sha256=jkl,100\n"
    )
    elsewhere = (
        "../../../bin/cbor2,sha256=zzz,200\n"
        "cbor2-5.9.0.dist-info/RECORD,,\n"
        "cbor2-5.9.0.dist-info/METADATA,sha256=def,20\n"
        "cbor2-5.9.0.dist-info/REQUESTED,sha256=lmno,0\n"
        "cbor2/__init__.py,sha256=abc,10\n"
    )

    assert admission._record_digest(local) == admission._record_digest(elsewhere)
    changed = local.replace("cbor2/__init__.py,sha256=abc,10", "cbor2/__init__.py,sha256=xyz,10")
    assert admission._record_digest(changed) != admission._record_digest(local)


def test_stage_writes_the_complete_artifact_set_and_verifies(tmp_path: Path) -> None:
    package = make_release(tmp_path)
    out = staging(tmp_path)

    result = run_tool(
        "stage",
        "--root",
        str(tmp_path),
        "--release-dir",
        str(package),
        "--out",
        str(out),
    )

    assert result.returncode == 0, result.stderr + result.stdout
    for name in (
        "cmd_executor.abi.json",
        "cmd_executor.creation.hex",
        "cmd_executor.error_map.json",
        "cmd_executor.immutables.json",
        "cmd_executor.method_identifiers.json",
        "cmd_executor.runtime.hex",
    ):
        assert (out / "artifacts" / name).is_file(), name
    build = json.loads((out / "build.json").read_text())
    assert set(build) == {
        "build_id",
        "release_id",
        "toolchain",
        "toolchain_sha256",
        "source_closure_sha256",
        "files",
    }
    assert build["release_id"] == "cmd_executor/2"
    assert build["build_id"] == f"cmd_executor/2@{build['toolchain_sha256'][:16]}"

    verify = run_tool(
        "verify",
        "--root",
        str(tmp_path),
        "--release-dir",
        str(package),
        "--staging",
        str(out),
    )
    assert verify.returncode == 0, verify.stderr + verify.stdout


def test_verify_refuses_a_tampered_artifact(tmp_path: Path) -> None:
    package = make_release(tmp_path)
    out = staging(tmp_path)
    assert (
        run_tool(
            "stage", "--root", str(tmp_path), "--release-dir", str(package), "--out", str(out)
        ).returncode
        == 0
    )

    runtime = out / "artifacts" / "cmd_executor.runtime.hex"
    runtime.write_text("00" + runtime.read_text()[2:])

    verify = run_tool(
        "verify", "--root", str(tmp_path), "--release-dir", str(package), "--staging", str(out)
    )

    assert verify.returncode != 0
    assert "cmd_executor.runtime.hex" in verify.stderr


def test_expect_refuses_a_different_toolchain(tmp_path: Path) -> None:
    package = make_release(tmp_path)
    out = staging(tmp_path)

    result = run_tool(
        "stage",
        "--root",
        str(tmp_path),
        "--release-dir",
        str(package),
        "--out",
        str(out),
        "--expect",
        "00" * 32,
    )

    assert result.returncode != 0
    assert "toolchain" in result.stderr


def test_append_refuses_a_failing_gate(tmp_path: Path) -> None:
    package = make_release(tmp_path)
    out = staging(tmp_path)
    assert (
        run_tool(
            "stage", "--root", str(tmp_path), "--release-dir", str(package), "--out", str(out)
        ).returncode
        == 0
    )

    result = run_tool(
        "append",
        "--root",
        str(tmp_path),
        "--release-dir",
        str(package),
        "--staging",
        str(out),
        "--gate",
        "exit 7",
    )

    assert result.returncode != 0
    assert not (package / "builds").exists()


def test_append_installs_the_build_and_regenerates_the_index(tmp_path: Path) -> None:
    package = make_release(tmp_path)
    out = staging(tmp_path)
    assert (
        run_tool(
            "stage", "--root", str(tmp_path), "--release-dir", str(package), "--out", str(out)
        ).returncode
        == 0
    )

    result = run_tool(
        "append",
        "--root",
        str(tmp_path),
        "--release-dir",
        str(package),
        "--staging",
        str(out),
        "--gate",
        "true",
    )

    assert result.returncode == 0, result.stderr + result.stdout
    build = json.loads((out / "build.json").read_text())
    suffix = build["toolchain_sha256"][:16]
    installed = package / "builds" / suffix
    assert (installed / "build.json").is_file()
    assert (installed / "artifacts" / "cmd_executor.method_identifiers.json").is_file()
    index = json.loads((tmp_path / INDEX).read_text())
    assert build["build_id"] in {entry["build_id"] for entry in index["builds"]}

    second = run_tool(
        "append",
        "--root",
        str(tmp_path),
        "--release-dir",
        str(package),
        "--staging",
        str(out),
        "--gate",
        "true",
    )
    assert second.returncode != 0
