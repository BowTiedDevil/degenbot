#!/usr/bin/env python3
"""Admit cmd_executor build records (ADR-118 D2/D5).

A build record is a certified derivation of ONE release package under ONE
toolchain identity. This tool is the single path that creates one:

  identity   print the running environment's canonical toolchain identity and
             the build key derived from it
  stage      compile the release source TWICE under the running toolchain, prove
             byte-reproduction, and write a candidate (artifacts + build.json)
  verify     recompile and byte-compare against the candidate's declared files
  append     verify, run the behavioral gate command, then install the candidate
             under releases/vN/builds/<key>/ and regenerate the release index

The toolchain identity is the same canonical structure the release ratchet
hashes: python, vyper, effective codegen settings, and the resolved
bytecode-affecting distributions. --expect pins the identity an operator
intends; any mismatch fails closed (no root substitution). The double compile
is the reproduction probe: one noisy environment cannot admit a build.
"""

from __future__ import annotations

import argparse
import dataclasses
import hashlib
import importlib.metadata
import json
import platform
import shutil
import subprocess  # ruff: ignore[suspicious-subprocess-import] -- operator gate command, caller-supplied
import sys
import warnings
from pathlib import Path
from typing import Any

import vyper
from vyper.compiler.settings import Settings

REPO_RELEASES = Path("rust/crates/foundation/degenbot-executor/releases")
ARTIFACT_BASENAMES = (
    "cmd_executor.abi.json",
    "cmd_executor.creation.hex",
    "cmd_executor.error_map.json",
    "cmd_executor.immutables.json",
    "cmd_executor.method_identifiers.json",
    "cmd_executor.runtime.hex",
)
OUTPUT_FORMATS = [
    "abi",
    "bytecode",
    "bytecode_runtime",
    "layout",
    "method_identifiers",
    "source_map_runtime",
]
# The declared bytecode-affecting transitive distribution set: vyper's version
# is its own identity field, so the set names what the compiler pulls in that
# can move the bytes (the metadata CBOR encoder).
BYTECODE_AFFECTING_DISTS = ("cbor2",)


class AdmissionError(Exception):
    """The candidate cannot be admitted; nothing is installed."""


def canonical(payload: dict[str, Any]) -> str:
    return json.dumps(payload, indent=2, sort_keys=True) + "\n"


def _normalize(value: Any) -> str:
    if value is None:
        return "default"
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (set, frozenset, list, tuple)):
        return ",".join(sorted(str(item) for item in value))
    if hasattr(value, "name"):
        return str(value.name).lower()
    return str(value)


def _record_digest(record: str) -> str:
    """Hash distribution content, not install-time RECORD noise.

    An installed RECORD also lists console scripts outside site-packages (their
    generated-script hash embeds the absolute venv interpreter path) and
    installer-owned metadata. Neither is distribution content, and both vary
    across machines; hashing only the sorted in-site-packages rows keeps the
    toolchain key portable across venvs.
    """
    rows: list[str] = []
    for line in record.splitlines():
        if not line:
            continue
        path = line.partition(",")[0]
        parts = path.split("/")
        if ".." in parts or path.startswith("/"):
            continue
        if (
            len(parts) >= 2
            and parts[0].endswith(".dist-info")
            and parts[1] in {"INSTALLER", "REQUESTED", "RECORD", "direct_url.json"}
        ):
            continue
        rows.append(line)
    if not rows:
        msg = "distribution RECORD has no in-site-packages files"
        raise AdmissionError(msg)
    return "sha256:" + hashlib.sha256("\n".join(sorted(rows)).encode()).hexdigest()


def toolchain_identity() -> dict[str, Any]:
    codegen = {
        field.name: _normalize(getattr(Settings(), field.name))
        for field in dataclasses.fields(Settings)
    }
    dists: dict[str, str] = {}
    for name in BYTECODE_AFFECTING_DISTS:
        record = importlib.metadata.distribution(name).read_text("RECORD")
        if record is None:
            raise AdmissionError(f"bytecode-affecting distribution {name} has no RECORD")
        dists[name] = _record_digest(record)
    return {
        "python": f"{platform.python_implementation()} {platform.python_version()}",
        "vyper": vyper.__long_version__,
        "codegen": codegen,
        "dists": dists,
    }


def identity_record() -> dict[str, Any]:
    toolchain = toolchain_identity()
    digest = hashlib.sha256(canonical(toolchain).encode()).hexdigest()
    return {
        "toolchain": toolchain,
        "toolchain_sha256": digest,
        "build_key_hint": digest[:16],
    }


def _source_closure(release_dir: Path) -> str:
    digest = hashlib.sha256()
    inputs = sorted(
        path for path in release_dir.rglob("*") if path.is_file() and path.suffix in {".vy", ".vyi"}
    )
    if not inputs:
        raise AdmissionError(f"no Vyper sources under {release_dir}")
    for path in inputs:
        digest.update(path.relative_to(release_dir).as_posix().encode())
        digest.update(b"\0")
        digest.update(path.read_bytes())
    return digest.hexdigest()


def compile_release(release_dir: Path) -> dict[str, str]:
    """Compile the release source once; return the six artifacts as file bytes."""
    return compile_source(release_dir / "contract.vy")


def compile_source(source: Path) -> dict[str, str]:
    """Compile one executor source once; return the six artifacts as file bytes."""
    if not source.is_file():
        raise AdmissionError(f"release source {source} is missing")
    with warnings.catch_warnings():
        # The release source reads immutables unqualified (frozen as accepted);
        # vyper's deprecation warnings for that are expected here.
        warnings.simplefilter("ignore")
        compiled = vyper.compile_code(
            source.read_text(encoding="utf-8"),
            contract_path=source,
            output_formats=OUTPUT_FORMATS,
            settings=Settings(),
        )
    error_map = compiled["source_map_runtime"].get("error_map", {})
    return {
        "cmd_executor.abi.json": json.dumps(compiled["abi"], indent=0).encode(),
        "cmd_executor.creation.hex": compiled["bytecode"].removeprefix("0x").strip().encode(),
        "cmd_executor.error_map.json": json.dumps(error_map, indent=0).encode(),
        "cmd_executor.immutables.json": json.dumps(
            compiled["layout"]["code_layout"], indent=0
        ).encode(),
        "cmd_executor.method_identifiers.json": json.dumps(
            compiled["method_identifiers"], indent=0
        ).encode(),
        "cmd_executor.runtime.hex": compiled["bytecode_runtime"]
        .removeprefix("0x")
        .strip()
        .encode(),
    }


def reproduced(release_dir: Path) -> dict[str, str]:
    """Compile twice; identical output bytes are the reproduction proof."""
    first = compile_release(release_dir)
    second = compile_release(release_dir)
    for name in ARTIFACT_BASENAMES:
        if first[name] != second[name]:
            raise AdmissionError(f"compile is not reproducible: {name} differs between compiles")
    return first


def _declared_paths(
    args: argparse.Namespace, release_dir: Path, suffix: str, *, alias: bool
) -> list[str]:
    root = Path(args.root).resolve()
    if alias:
        alias_dir = Path(args.alias_artifacts).resolve()
        return sorted(
            (alias_dir / name).relative_to(root).as_posix() for name in ARTIFACT_BASENAMES
        )
    release_rel = release_dir.resolve().relative_to(root).as_posix()
    return sorted(f"{release_rel}/builds/{suffix}/artifacts/{name}" for name in ARTIFACT_BASENAMES)


def _build_record(
    args: argparse.Namespace, release_dir: Path, *, alias: bool
) -> tuple[dict[str, Any], dict[str, str]]:
    identity = identity_record()
    if args.expect is not None and args.expect != identity["toolchain_sha256"]:
        raise AdmissionError(
            f"running toolchain {identity['toolchain_sha256']} does not match the expected "
            f"toolchain {args.expect}; refusing to substitute the root environment"
        )
    toolchain = identity["toolchain"]
    digest = identity["toolchain_sha256"]
    ordinal = int(release_dir.name.removeprefix("v"))
    release_id = f"cmd_executor/{ordinal}"
    artifacts = reproduced(release_dir)
    files = _declared_paths(args, release_dir, digest[:16], alias=alias)
    record: dict[str, Any] = {
        "build_id": f"{release_id}@{digest[:16]}",
        "release_id": release_id,
        "toolchain": toolchain,
        "toolchain_sha256": digest,
        "source_closure_sha256": _source_closure(release_dir),
        "files": files,
    }
    if alias:
        record["grandfathered_alias"] = True
    return record, artifacts


def cmd_identity(_args: argparse.Namespace) -> int:
    print(canonical(identity_record()), end="")
    return 0


def designated_build(root: Path) -> tuple[dict[str, Any], Path]:
    """Resolve the designator to (build record, build.json path).

    The designator names one build; consumers derive artifact paths
    structurally: an alias build's artifacts are the release package's own
    paths, any other build's are under its own builds/<key>/artifacts/.
    """
    designation_path = root / REPO_RELEASES / "designation.json"
    try:
        designation = json.loads(designation_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise AdmissionError(f"unreadable designator {designation_path}: {error}") from error
    if set(designation) != {"release_id", "build_id"}:
        raise AdmissionError(f"{designation_path}: expected exactly release_id and build_id")
    build_id = designation["build_id"]
    if not build_id.startswith(f"{designation['release_id']}@"):
        raise AdmissionError(f"{designation_path}: build_id does not match release_id")
    key = build_id.split("@", 1)[1]
    ordinal = designation["release_id"].split("/", 1)[1]
    build_json = root / REPO_RELEASES / f"v{ordinal}" / "builds" / key / "build.json"
    try:
        record = json.loads(build_json.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise AdmissionError(
            f"designated build record {build_json} is unreadable: {error}"
        ) from error
    if record.get("build_id") != build_id:
        raise AdmissionError(f"{designation_path}: designated build_id does not match {build_json}")
    return record, build_json


def designated_artifact(record: dict[str, Any], root: Path, basename: str) -> Path:
    """Resolve one artifact of a build record to its committed path."""
    matches = [value for value in record["files"] if Path(value).name == basename]
    if len(matches) != 1:
        raise AdmissionError(
            f"build {record['build_id']} declares {len(matches)} files named {basename}"
        )
    return root / matches[0]


def cmd_designate(args: argparse.Namespace) -> int:
    root = Path(args.root).resolve()
    expected = build_id = args.build_id
    if "@" not in build_id:
        msg = "designate requires a full build id (cmd_executor/N@<key>)"
        raise AdmissionError(msg)
    try:
        index = json.loads((root / REPO_RELEASES / "index.json").read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise AdmissionError(f"unreadable release index: {error}") from error
    known = {entry["build_id"] for entry in index.get("builds", [])}
    if expected not in known:
        raise AdmissionError(
            f"build {expected} is not an accepted build record; "
            "designator points at appended records only"
        )
    release_id = build_id.split("@", 1)[0]
    designation = {"release_id": release_id, "build_id": build_id}
    (root / REPO_RELEASES / "designation.json").write_text(canonical(designation), encoding="utf-8")
    print(f"designated {build_id}")
    return 0


def cmd_resolve(args: argparse.Namespace) -> int:
    root = Path(args.root).resolve()
    record, build_json = designated_build(root)
    paths = {
        name: designated_artifact(record, root, name).relative_to(root).as_posix()
        for name in ARTIFACT_BASENAMES
    }
    print(
        canonical({
            "record": record,
            "build_json": build_json.relative_to(root).as_posix(),
            "artifacts": paths,
        }),
        end="",
    )
    return 0


def cmd_stage(args: argparse.Namespace) -> int:
    release_dir = Path(args.release_dir).resolve()
    alias = args.alias_artifacts is not None
    record, artifacts = _build_record(args, release_dir, alias=alias)
    out = Path(args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)

    if alias:
        alias_dir = Path(args.alias_artifacts).resolve()
        for name in ARTIFACT_BASENAMES:
            target = alias_dir / name
            if not target.is_file():
                raise AdmissionError(f"alias target {target} is missing")
            if target.read_bytes() != artifacts[name]:
                raise AdmissionError(
                    f"alias target {target} does not match the reproduction; "
                    "the grandfathered record would be false"
                )
    else:
        (out / "artifacts").mkdir(exist_ok=True)
        for name, data in artifacts.items():
            (out / "artifacts" / name).write_bytes(data)

    (out / "build.json").write_text(canonical(record), encoding="utf-8")
    print(f"staged {record['build_id']} under {out}")
    return 0


def _verify(args: argparse.Namespace) -> tuple[dict[str, Any], dict[str, str]]:
    release_dir = Path(args.release_dir).resolve()
    staging_dir = Path(args.staging).resolve()
    record = json.loads((staging_dir / "build.json").read_text(encoding="utf-8"))
    identity = identity_record()
    if record["toolchain_sha256"] != identity["toolchain_sha256"]:
        raise AdmissionError(
            f"staged record was built under toolchain {record['toolchain_sha256']}, but the "
            f"running toolchain is {identity['toolchain_sha256']}; verify under the recorded toolchain"
        )
    artifacts = reproduced(release_dir)
    alias = bool(record.get("grandfathered_alias"))
    root = Path(args.root).resolve()
    for declared in record["files"]:
        name = Path(declared).name
        expected = (
            (root / declared).read_bytes()
            if alias
            else (staging_dir / "artifacts" / name).read_bytes()
        )
        if artifacts[name] != expected:
            raise AdmissionError(f"recompile does not reproduce {declared}")
    return record, artifacts


def cmd_verify(args: argparse.Namespace) -> int:
    record, _ = _verify(args)
    print(f"verified {record['build_id']} against a fresh reproduction")
    return 0


def _install_append(*, staging_dir: Path, target: Path, record: dict[str, Any], root: Path) -> None:
    shutil.copyfile(staging_dir / "build.json", target / "build.json")
    if not record.get("grandfathered_alias"):
        shutil.copytree(staging_dir / "artifacts", target / "artifacts")
    ratchet = Path(__file__).resolve().parent / "executor_release_ratchet.py"
    generated = subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true] -- one explicit argv
        [sys.executable, str(ratchet), "generate", "--root", str(root)],
        check=False,
    )
    if generated.returncode != 0:
        msg = "release index regeneration failed; nothing was appended"
        raise AdmissionError(msg)


def cmd_append(args: argparse.Namespace) -> int:
    release_dir = Path(args.release_dir).resolve()
    record, _ = _verify(args)
    root = Path(args.root).resolve()

    gate = args.gate
    if gate:
        result = subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true] -- caller-supplied gate
            ["sh", "-c", gate],  # ruff: ignore[start-process-with-partial-path] -- sh PATH lookup is intended
            cwd=root,
            check=False,
        )
        if result.returncode != 0:
            raise AdmissionError(f"behavioral gate failed ({result.returncode}): {gate}")

    suffix = record["toolchain_sha256"][:16]
    target = release_dir / "builds" / suffix
    if target.exists():
        raise AdmissionError(f"{target} already exists; build records append, never overwrite")

    staging_dir = Path(args.staging).resolve()
    target.mkdir(parents=True)
    try:
        _install_append(staging_dir=staging_dir, target=target, record=record, root=root)
    except BaseException:
        shutil.rmtree(target, ignore_errors=True)
        raise
    print(f"appended {record['build_id']} at {target}")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "command", choices=("identity", "stage", "verify", "append", "designate", "resolve")
    )
    parser.add_argument("--build-id")
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1])
    parser.add_argument("--release-dir", type=Path)
    parser.add_argument("--out", type=Path)
    parser.add_argument("--staging", type=Path)
    parser.add_argument("--expect")
    parser.add_argument("--alias-artifacts", type=Path)
    parser.add_argument("--gate")

    args = parser.parse_args()
    if args.command in {"stage", "verify", "append"} and args.release_dir is None:
        parser.error(f"{args.command} requires --release-dir")
    if args.command == "stage" and args.out is None:
        parser.error("stage requires --out")
    if args.command in {"verify", "append"} and args.staging is None:
        parser.error(f"{args.command} requires --staging")
    if args.command == "designate" and args.build_id is None:
        parser.error("designate requires --build-id")
    handlers = {
        "identity": cmd_identity,
        "stage": cmd_stage,
        "verify": cmd_verify,
        "append": cmd_append,
        "designate": cmd_designate,
        "resolve": cmd_resolve,
    }
    try:
        return handlers[args.command](args)
    except AdmissionError as error:
        print(f"executor build admission: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
